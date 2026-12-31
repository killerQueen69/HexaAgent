//! Home Assistant door-sensor REST + WebSocket watcher for Hexa-MicPrivacy.
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use std::{
    collections::HashMap,
    io::Read,
    net::TcpStream,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tungstenite::{
    Message, WebSocket, client::IntoClientRequest, client_tls_with_config, http::HeaderValue,
    stream::MaybeTlsStream,
};
use url::{Host, Url};

const IO_TIMEOUT: Duration = Duration::from_secs(5);
const REST_TIMEOUT: Duration = Duration::from_secs(15);
const WS_POLL_TIMEOUT: Duration = Duration::from_secs(2);
const WS_PING_INTERVAL: Duration = Duration::from_secs(15);
const WS_LIVENESS_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE: u64 = 2 * 1024 * 1024;
const MAX_WS_MESSAGE: usize = 256 * 1024;

#[derive(Clone, Default, Eq, PartialEq)]
pub struct HaCredentials {
    pub url: String,
    pub token: String,
}

impl HaCredentials {
    pub fn configured(&self) -> bool {
        !self.url.trim().is_empty() && !self.token.trim().is_empty()
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct HaAttributes {
    #[serde(default)]
    friendly_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct HaEntity {
    pub entity_id: String,
    pub state: String,
    #[serde(default)]
    attributes: HaAttributes,
}

impl HaEntity {
    pub fn name(&self) -> &str {
        self.attributes
            .friendly_name
            .as_deref()
            .unwrap_or(&self.entity_id)
    }

    pub fn domain(&self) -> &str {
        self.entity_id
            .split_once('.')
            .map_or("", |(domain, _)| domain)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DoorState {
    Unknown,
    Offline,
    Open,
    Closed,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HaStatus {
    #[default]
    NotConfigured,
    Connecting,
    Connected,
    Offline,
    AuthenticationFailed,
}

pub fn door_state(raw: Option<&str>) -> DoorState {
    match raw.map(str::trim) {
        Some("on" | "open") => DoorState::Open,
        Some("off" | "closed") => DoorState::Closed,
        _ => DoorState::Unknown,
    }
}

fn parse_url(raw: &str) -> Result<Url> {
    let raw = raw.trim();
    let parse = |address: &str| Url::parse(address).context("Invalid Home Assistant URL");
    let url = if raw
        .split_once("://")
        .is_some_and(|(scheme, _)| !scheme.contains('/'))
    {
        parse(raw)?
    } else {
        let https = parse(&format!("https://{raw}"))?;
        let local = match https.host() {
            Some(Host::Ipv4(ip)) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
            Some(Host::Ipv6(ip)) => {
                ip.is_unique_local() || ip.is_loopback() || ip.is_unicast_link_local()
            }
            Some(Host::Domain(host)) => {
                let host = host.trim_end_matches('.');
                !host.contains('.') || host.ends_with(".local") || host.ends_with(".home.arpa")
            }
            None => false,
        };
        if local {
            let http = parse(&format!("http://{raw}"))?;
            if http.port() == Some(443) {
                https
            } else {
                http
            }
        } else {
            https
        }
    };
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "Home Assistant URL must use HTTP or HTTPS"
    );
    ensure!(
        !url.host_str().unwrap_or("").is_empty(),
        "Home Assistant URL needs a host"
    );
    Ok(url)
}

fn api_url(creds: &HaCredentials, path: &str) -> Result<String> {
    let mut url = parse_url(&creds.url)?;
    let prefix = url.path().trim_end_matches('/').to_owned();
    let suffix = path.trim_start_matches('/');
    url.set_path(&if suffix.is_empty() {
        format!("{prefix}/api/")
    } else {
        format!("{prefix}/api/{suffix}")
    });
    Ok(url.into())
}

#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn macos_tls_config() -> Result<Arc<rustls::ClientConfig>> {
    use rustls_platform_verifier::BuilderVerifierExt;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_platform_verifier()?
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn http_client() -> Result<ureq::Agent> {
    let builder = ureq::AgentBuilder::new()
        .timeout(REST_TIMEOUT)
        .timeout_connect(IO_TIMEOUT)
        .timeout_read(REST_TIMEOUT)
        .timeout_write(IO_TIMEOUT)
        .user_agent(concat!("HexaMicPrivacy/", env!("CARGO_PKG_VERSION")));
    #[cfg(target_os = "macos")]
    let builder = builder.tls_config(macos_tls_config()?);
    Ok(builder.build())
}

fn response_json<T: serde::de::DeserializeOwned>(response: ureq::Response) -> Result<T> {
    let mut buf = Vec::new();
    response
        .into_reader()
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut buf)?;
    ensure!(buf.len() as u64 <= MAX_RESPONSE, "Response too large");
    Ok(serde_json::from_slice(&buf)?)
}

fn get_json<T: serde::de::DeserializeOwned>(creds: &HaCredentials, path: &str) -> Result<T> {
    let url = api_url(creds, path)?;
    let resp = http_client()?
        .get(&url)
        .set("Authorization", &format!("Bearer {}", creds.token))
        .call()
        .map_err(|e| anyhow!("Home Assistant request failed: {e}"))?;
    response_json(resp)
}

pub fn list_binary_sensors(creds: &HaCredentials) -> Result<Vec<HaEntity>> {
    struct BinarySensors(Vec<HaEntity>);
    impl<'de> Deserialize<'de> for BinarySensors {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = BinarySensors;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a JSON array of HA entities")
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> std::result::Result<Self::Value, A::Error> {
                    let mut out = Vec::new();
                    while let Some(e) = seq.next_element::<HaEntity>()? {
                        if e.domain() == "binary_sensor" {
                            out.push(e);
                        }
                    }
                    Ok(BinarySensors(out))
                }
            }
            d.deserialize_seq(V)
        }
    }
    ensure!(creds.configured(), "Home Assistant is not configured");
    let mut sensors = get_json::<BinarySensors>(creds, "states")?.0;
    sensors.sort_by(|a, b| {
        a.name()
            .to_lowercase()
            .cmp(&b.name().to_lowercase())
            .then_with(|| a.entity_id.cmp(&b.entity_id))
    });
    Ok(sensors)
}

pub fn probe_door(creds: &HaCredentials, entity_id: &str) -> Result<DoorState> {
    let entity: HaEntity = get_json(creds, &format!("states/{entity_id}"))?;
    Ok(door_state(Some(&entity.state)))
}

enum RestProbe {
    Connected(DoorState),
    AuthFailed,
    Offline,
}

fn probe_rest_status(creds: &HaCredentials, door: &str) -> RestProbe {
    let Ok(agent) = http_client() else {
        return RestProbe::Offline;
    };
    let Ok(url) = api_url(creds, &format!("states/{door}")) else {
        return RestProbe::Offline;
    };
    match agent
        .get(&url)
        .set("Authorization", &format!("Bearer {}", creds.token))
        .call()
    {
        Ok(response) if (200..300).contains(&response.status()) => {
            let Ok(entity) = response_json::<HaEntity>(response) else {
                return RestProbe::Offline;
            };
            RestProbe::Connected(door_state(Some(&entity.state)))
        }
        Ok(response) if matches!(response.status(), 401 | 403) => RestProbe::AuthFailed,
        Err(ureq::Error::Status(401 | 403, _)) => RestProbe::AuthFailed,
        _ => RestProbe::Offline,
    }
}

pub struct DoorWatch {
    cancel: Arc<AtomicBool>,
    worker: thread::Thread,
}

impl DoorWatch {
    pub fn start(
        creds: HaCredentials,
        door_entity: String,
        mut report: impl FnMut(DoorState, HaStatus) + Send + 'static,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let worker = thread::spawn(move || {
            let mut previous = None;
            let mut emit = |state, status| {
                let current = (state, status);
                if !stop.load(Ordering::Acquire) && previous != Some(current) {
                    previous = Some(current);
                    report(state, status);
                }
            };
            while !stop.load(Ordering::Acquire) {
                let mut status = HaStatus::Connecting;
                if let Err(error) = watch_once(&creds, &door_entity, &stop, &mut |state, next| {
                    status = next;
                    emit(state, next);
                }) {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    eprintln!("HA door watch disconnected ({error:#}); probing REST");
                    if status == HaStatus::AuthenticationFailed {
                        emit(DoorState::Unknown, HaStatus::AuthenticationFailed);
                        thread::park_timeout(Duration::from_secs(5));
                        continue;
                    }
                    match probe_rest_status(&creds, &door_entity) {
                        RestProbe::Connected(ds) => {
                            emit(ds, HaStatus::Connected);
                            let retry_ws_at = Instant::now() + Duration::from_secs(6);
                            while !stop.load(Ordering::Acquire) && Instant::now() < retry_ws_at {
                                thread::park_timeout(Duration::from_secs(2));
                                if stop.load(Ordering::Acquire) {
                                    break;
                                }
                                match probe_rest_status(&creds, &door_entity) {
                                    RestProbe::Connected(ds) => emit(ds, HaStatus::Connected),
                                    RestProbe::AuthFailed => {
                                        emit(DoorState::Unknown, HaStatus::AuthenticationFailed);
                                        break;
                                    }
                                    RestProbe::Offline => {
                                        emit(DoorState::Offline, HaStatus::Offline);
                                        break;
                                    }
                                }
                            }
                            continue;
                        }
                        RestProbe::AuthFailed => {
                            emit(DoorState::Unknown, HaStatus::AuthenticationFailed);
                            thread::park_timeout(Duration::from_secs(5));
                            continue;
                        }
                        RestProbe::Offline => {
                            let (state, next_status) =
                                if error.downcast_ref::<DoorOffline>().is_some() {
                                    (DoorState::Offline, HaStatus::Offline)
                                } else {
                                    (
                                        DoorState::Unknown,
                                        if status == HaStatus::Connecting {
                                            HaStatus::Offline
                                        } else {
                                            status
                                        },
                                    )
                                };
                            emit(state, next_status);
                        }
                    }
                }
                if !stop.load(Ordering::Acquire) {
                    thread::park_timeout(Duration::from_secs(2));
                }
            }
        });
        Self {
            cancel,
            worker: worker.thread().clone(),
        }
    }
}

impl Drop for DoorWatch {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.worker.unpark();
    }
}

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

#[derive(Debug)]
struct DoorOffline;

impl std::fmt::Display for DoorOffline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Home Assistant is unreachable")
    }
}

impl std::error::Error for DoorOffline {}

fn ws_error(error: tungstenite::Error) -> anyhow::Error {
    use tungstenite::Error;
    match error {
        Error::Io(_)
        | Error::ConnectionClosed
        | Error::AlreadyClosed
        | Error::Protocol(tungstenite::error::ProtocolError::ResetWithoutClosingHandshake) => {
            anyhow!(DoorOffline)
        }
        Error::Http(response) if response.status().is_server_error() => anyhow!(DoorOffline),
        _ => anyhow!("Home Assistant WebSocket exchange failed"),
    }
}

fn interleave_addrs(addrs: Vec<std::net::SocketAddr>) -> Vec<std::net::SocketAddr> {
    let (v4, v6): (Vec<_>, Vec<_>) = addrs.into_iter().partition(std::net::SocketAddr::is_ipv4);
    let mut out = Vec::with_capacity(v4.len() + v6.len());
    let mut i4 = v4.into_iter();
    let mut i6 = v6.into_iter();
    loop {
        match (i4.next(), i6.next()) {
            (Some(a), Some(b)) => {
                out.push(a);
                out.push(b);
            }
            (Some(a), None) => {
                out.push(a);
                out.extend(i4);
                break;
            }
            (None, Some(b)) => {
                out.push(b);
                out.extend(i6);
                break;
            }
            (None, None) => break,
        }
    }
    out
}

fn set_socket_timeouts(socket: &Socket, read: Duration, write: Duration) -> std::io::Result<()> {
    let tcp = match socket.get_ref() {
        MaybeTlsStream::Plain(s) => s,
        #[cfg(target_os = "macos")]
        MaybeTlsStream::Rustls(s) => s.get_ref(),
        #[cfg(not(target_os = "macos"))]
        MaybeTlsStream::NativeTls(s) => s.get_ref(),
        _ => return Ok(()),
    };
    tcp.set_read_timeout(Some(read))?;
    tcp.set_write_timeout(Some(write))?;
    Ok(())
}

fn connect_ws(creds: &HaCredentials, stop: &AtomicBool) -> Result<Socket> {
    let mut url = parse_url(&creds.url)?;
    let secure = url.scheme() == "https";
    url.set_scheme(if secure { "wss" } else { "ws" })
        .map_err(|_| anyhow!("Invalid Home Assistant URL"))?;
    let prefix = url.path().trim_end_matches('/').to_owned();
    url.set_path(&format!("{prefix}/api/websocket"));
    let connect_deadline = Instant::now() + REST_TIMEOUT;
    let mut tcp = None;
    for address in interleave_addrs(url.socket_addrs(|| None).context(DoorOffline)?) {
        let remaining = connect_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stop.load(Ordering::Acquire) {
            break;
        }
        if let Ok(stream) = TcpStream::connect_timeout(&address, remaining.min(IO_TIMEOUT)) {
            tcp = Some(stream);
            break;
        }
    }
    let tcp = tcp.context(DoorOffline)?;
    tcp.set_read_timeout(Some(REST_TIMEOUT))?;
    tcp.set_write_timeout(Some(REST_TIMEOUT))?;
    let mut request = url.as_str().into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", creds.token))?,
    );
    request.headers_mut().insert(
        "User-Agent",
        HeaderValue::from_static(concat!("HexaMicPrivacy/", env!("CARGO_PKG_VERSION"))),
    );
    let config = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE))
        .max_frame_size(Some(MAX_WS_MESSAGE));
    let connector = if secure {
        #[cfg(target_os = "macos")]
        {
            Some(tungstenite::Connector::Rustls(macos_tls_config()?))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Some(tungstenite::Connector::NativeTls(
                native_tls::TlsConnector::new()?,
            ))
        }
    } else {
        None
    };
    let (socket, _) = client_tls_with_config(request, tcp, Some(config), connector).map_err(
        |error| match error {
            tungstenite::HandshakeError::Failure(error) => ws_error(error),
            tungstenite::HandshakeError::Interrupted(_) => anyhow!(DoorOffline),
        },
    )?;
    set_socket_timeouts(&socket, IO_TIMEOUT, IO_TIMEOUT)?;
    Ok(socket)
}

fn ws_send(socket: &mut Socket, value: serde_json::Value) -> Result<()> {
    socket
        .send(Message::Text(value.to_string().into()))
        .map_err(ws_error)
}

fn watch_once(
    creds: &HaCredentials,
    door: &str,
    stop: &AtomicBool,
    report: &mut impl FnMut(DoorState, HaStatus),
) -> Result<()> {
    let mut socket = connect_ws(creds, stop)?;
    set_socket_timeouts(&socket, WS_POLL_TIMEOUT, IO_TIMEOUT)?;
    let mut states = HashMap::<String, String>::new();
    let mut last_activity = Instant::now();
    let initial_deadline = Instant::now() + REST_TIMEOUT;
    let mut next_ping_id = 2u64;
    let mut ping_sent_at: Option<Instant> = None;
    let mut authentication_sent = false;
    let mut subscription_requested = false;
    let mut subscribed = false;
    let mut initialized = false;
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if !initialized && Instant::now() >= initial_deadline {
            ensure!(
                !subscription_requested,
                "Home Assistant did not send initial entity state"
            );
            bail!(DoorOffline);
        }
        let msg = match socket.read() {
            Ok(msg) => msg,
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                if !initialized {
                    ensure!(Instant::now() < initial_deadline, DoorOffline);
                    continue;
                }
                ensure!(last_activity.elapsed() < WS_LIVENESS_TIMEOUT, DoorOffline);
                if last_activity.elapsed() >= WS_PING_INTERVAL && ping_sent_at.is_none() {
                    ws_send(
                        &mut socket,
                        serde_json::json!({"id": next_ping_id, "type": "ping"}),
                    )?;
                    next_ping_id = next_ping_id.wrapping_add(1).max(2);
                    ping_sent_at = Some(Instant::now());
                }
                continue;
            }
            Err(error) => return Err(ws_error(error)),
        };
        last_activity = Instant::now();
        ping_sent_at = None;
        let text = match msg {
            Message::Text(text) => text,
            Message::Ping(data) => {
                socket.send(Message::Pong(data)).map_err(ws_error)?;
                continue;
            }
            Message::Pong(_) => continue,
            Message::Close(_) => bail!(DoorOffline),
            _ => continue,
        };
        let value: serde_json::Value =
            serde_json::from_str(&text).context("Invalid Home Assistant WebSocket message")?;
        match value["type"].as_str().unwrap_or("") {
            "auth_required" if !authentication_sent => {
                ws_send(
                    &mut socket,
                    serde_json::json!({"type":"auth", "access_token":creds.token}),
                )?;
                authentication_sent = true;
            }
            "auth_ok" if authentication_sent && !subscription_requested && !initialized => {
                ws_send(
                    &mut socket,
                    serde_json::json!({"id":1, "type":"subscribe_entities", "entity_ids":[door]}),
                )?;
                subscription_requested = true;
            }
            "auth_invalid" => {
                report(DoorState::Unknown, HaStatus::AuthenticationFailed);
                bail!("Home Assistant authentication failed");
            }
            "result" if subscription_requested && value["id"] == 1 && !subscribed => {
                ensure!(
                    value["success"] == true,
                    "Home Assistant entity subscription failed"
                );
                subscribed = true;
            }
            "event" if subscribed && value["id"] == 1 => {
                apply_entity_event(&mut states, &value["event"]);
                initialized = true;
                let state = states.get(door).map(String::as_str);
                report(door_state(state), HaStatus::Connected);
            }
            _ => {}
        }
    }
}

fn apply_entity_event(states: &mut HashMap<String, String>, event: &serde_json::Value) {
    if let Some(added) = event["a"].as_object() {
        for (id, state) in added {
            if let Some(state) = state["s"].as_str() {
                states.insert(id.clone(), state.into());
            }
        }
    }
    if let Some(changed) = event["c"].as_object() {
        for (id, diff) in changed {
            if let Some(state) = diff["+"]["s"].as_str() {
                states.insert(id.clone(), state.into());
            }
        }
    }
    if let Some(removed) = event["r"].as_array() {
        for id in removed {
            if let Some(id) = id.as_str() {
                states.remove(id);
            }
        }
    }
}
