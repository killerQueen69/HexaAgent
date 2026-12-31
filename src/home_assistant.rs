use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    net::TcpStream,
    path::Path,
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

pub(crate) mod mpd;
pub(crate) mod notify_script;
mod power_automation;
mod wake;
pub(crate) mod wake_registration;

const IO_TIMEOUT: Duration = Duration::from_secs(5);
const REST_TIMEOUT: Duration = Duration::from_secs(15);
const WS_POLL_TIMEOUT: Duration = Duration::from_secs(2);
const WS_PING_INTERVAL: Duration = Duration::from_secs(15);
const WS_LIVENESS_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE: u64 = 2 * 1024 * 1024;
const MAX_WS_MESSAGE: usize = 256 * 1024;
const MAX_REGISTRY_WS_MESSAGE: usize = 16 * 1024 * 1024;

#[derive(Clone, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub url: String,
    pub token: String,
    #[serde(skip)]
    pub token_locked: bool,
}

impl Settings {
    pub fn configured(&self) -> bool {
        !self.url.trim().is_empty() && !self.token.trim().is_empty()
    }

    fn file(path: &Path) -> std::path::PathBuf {
        path.with_file_name("home-assistant.json")
    }

    pub fn load(path: &Path) -> Result<Self> {
        let bytes = match fs::read(Self::file(path)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let mut settings: Self =
            serde_json::from_slice(&bytes).context("Invalid Home Assistant settings")?;
        // If the token was migrated to the keychain, fetch it back.
        // Record transient keychain read failures so a later save never wipes the stored secret.
        if settings.token.is_empty() {
            match crate::keychain::get("home-assistant-token") {
                Ok(Some(token)) => settings.token = token,
                Ok(None) => (),
                Err(_) => settings.token_locked = true,
            }
        }
        Ok(settings)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if !self.url.is_empty() || !self.token.is_empty() {
            validate(self)?;
        }
        let disk_token = if self.token.is_empty() {
            if !self.token_locked {
                let _ = crate::keychain::delete("home-assistant-token");
            }
            String::new()
        } else if crate::keychain::set("home-assistant-token", &self.token)? {
            String::new()
        } else {
            self.token.clone()
        };
        let saved = Settings {
            token: disk_token,
            ..self.clone()
        };
        let bytes = serde_json::to_vec_pretty(&saved)?;
        crate::atomic_file::replace(&Self::file(path), &bytes)?;
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Entity {
    pub entity_id: String,
    pub state: String,
    #[serde(default)]
    attributes: serde_json::Value,
}

impl Entity {
    pub fn name(&self) -> &str {
        self.attributes["friendly_name"]
            .as_str()
            .unwrap_or(&self.entity_id)
    }
    pub fn domain(&self) -> &str {
        self.entity_id
            .split_once('.')
            .map_or("", |(domain, _)| domain)
    }
    pub fn unit(&self) -> Option<&str> {
        self.attributes["unit_of_measurement"]
            .as_str()
            .filter(|s| !s.is_empty())
    }
    pub fn device_class(&self) -> Option<&str> {
        self.attributes["device_class"]
            .as_str()
            .filter(|s| !s.is_empty())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    On,
    Off,
    Toggle,
    Press,
    Activate,
    Run,
    Trigger,
    Read,
}

const SWITCH: &[Action] = &[Action::On, Action::Off, Action::Toggle, Action::Read];
const INPUT_BOOLEAN: &[Action] = &[Action::On, Action::Off, Action::Toggle, Action::Read];
const SCENE: &[Action] = &[Action::Activate, Action::Read];
const SCRIPT: &[Action] = &[Action::Run, Action::Read];
const AUTOMATION: &[Action] = &[Action::Trigger, Action::Read];
const BUTTON: &[Action] = &[Action::Press, Action::Read];
const READ: &[Action] = &[Action::Read];

impl Action {
    pub fn for_domain(domain: &str) -> &'static [Action] {
        match domain {
            "switch" | "light" => SWITCH,
            "input_boolean" => INPUT_BOOLEAN,
            "scene" => SCENE,
            "script" => SCRIPT,
            "automation" => AUTOMATION,
            "button" => BUTTON,
            "sensor" | "binary_sensor" => READ,
            _ => &[],
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::On => "On",
            Self::Off => "Off",
            Self::Toggle => "Toggle",
            Self::Press => "Press",
            Self::Activate => "Activate",
            Self::Run => "Run",
            Self::Trigger => "Trigger",
            Self::Read => "Read",
        }
    }
    pub fn completed_label(self) -> &'static str {
        match self {
            Self::On => "Turned on",
            Self::Off => "Turned off",
            Self::Toggle => "Toggled",
            Self::Press => "Pressed",
            Self::Activate => "Activated",
            Self::Run => "Ran",
            Self::Trigger => "Triggered",
            Self::Read => "Read",
        }
    }
}

fn parse_url(raw: &str) -> Result<Url> {
    let raw = raw.trim();
    let parse = |address: &str| Url::parse(address).context("Enter a valid Home Assistant address");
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
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Home Assistant URL must not contain credentials, a query, or a fragment"
    );
    ensure!(
        !url.host_str().unwrap_or("").is_empty(),
        "Home Assistant URL needs a host"
    );
    Ok(url)
}

fn validate(settings: &Settings) -> Result<Url> {
    ensure!(
        !settings.token.trim().is_empty(),
        "Enter a Home Assistant long-lived access token"
    );
    parse_url(&settings.url)
}

fn validate_entity_id(entity_id: &str) -> Result<&str> {
    let (domain, object) = entity_id
        .split_once('.')
        .ok_or_else(|| anyhow!("Select a valid Home Assistant entity"))?;
    let valid_part = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    ensure!(
        valid_part(domain) && valid_part(object) && !object.contains('.'),
        "Select a valid Home Assistant entity"
    );
    Ok(domain)
}

fn api_url(settings: &Settings, path: &str) -> Result<String> {
    let mut url = validate(settings)?;
    let prefix = url.path().trim_end_matches('/');
    url.set_path(&format!("{prefix}/api/{path}"));
    Ok(url.to_string())
}

#[cfg(target_os = "macos")]
fn macos_tls_config() -> Result<std::sync::Arc<rustls::ClientConfig>> {
    use std::sync::Arc;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = rustls_platform_verifier::Verifier::new(provider.clone())?;
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

fn build_http_client(builder: ureq::AgentBuilder) -> Result<ureq::Agent> {
    #[cfg(target_os = "macos")]
    let builder = builder.tls_config(macos_tls_config()?);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.tls_connector(std::sync::Arc::new(native_tls::TlsConnector::new()?));
    Ok(builder.build())
}

pub(crate) fn http_client() -> Result<ureq::Agent> {
    client()
}

pub(crate) fn media_http_client() -> Result<ureq::Agent> {
    build_http_client(
        ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(15))
            .timeout_write(IO_TIMEOUT),
    )
}

pub(crate) fn download_http_client() -> Result<ureq::Agent> {
    build_http_client(
        ureq::AgentBuilder::new()
            .redirects(5)
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(30))
            .timeout_write(IO_TIMEOUT),
    )
}

fn client() -> Result<ureq::Agent> {
    build_http_client(
        ureq::AgentBuilder::new()
            .redirects(0)
            .timeout(REST_TIMEOUT)
            .timeout_connect(IO_TIMEOUT)
            .timeout_read(IO_TIMEOUT)
            .timeout_write(IO_TIMEOUT),
    )
}

fn http_error(error: ureq::Error) -> anyhow::Error {
    match error {
        ureq::Error::Status(code, _) => http_status_error(code),
        ureq::Error::Transport(_) => anyhow!("Home Assistant request failed"),
    }
}

fn http_status_error(code: u16) -> anyhow::Error {
    match code {
        401 => anyhow!(
            "Home Assistant rejected the token (HTTP 401); check the long-lived access token"
        ),
        403 => anyhow!("Home Assistant denied access (HTTP 403); check token permissions"),
        404 => anyhow!("Home Assistant returned HTTP 404; check the server URL and base path"),
        300..=399 => {
            anyhow!("Home Assistant redirected the request (HTTP {code}); use the final server URL")
        }
        _ => anyhow!("Home Assistant returned HTTP {code}"),
    }
}

fn get_json(settings: &Settings, path: &str) -> Result<serde_json::Value> {
    let response = client()?
        .get(&api_url(settings, path)?)
        .set("Authorization", &format!("Bearer {}", settings.token))
        .call()
        .map_err(http_error)?;
    if !(200..300).contains(&response.status()) {
        return Err(http_status_error(response.status()));
    }
    response_json(response)
}

fn get_optional_json(settings: &Settings, path: &str) -> Result<Option<serde_json::Value>> {
    let url = api_url(settings, path)?;
    let response = client()?
        .get(&url)
        .set("Authorization", &format!("Bearer {}", settings.token))
        .call();
    match response {
        Ok(response) if (200..300).contains(&response.status()) => {
            Ok(Some(response_json(response)?))
        }
        Ok(response) => Err(http_status_error(response.status())),
        Err(ureq::Error::Status(404, _)) => Ok(None),
        Err(error) => Err(http_error(error)),
    }
}

fn mutate_config_resource(
    settings: &Settings,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
    confirm_error: &str,
) -> Result<()> {
    let url = api_url(settings, path)?;
    let agent = client()?;
    let request = match method {
        "POST" => agent.post(&url),
        "DELETE" => agent.delete(&url),
        _ => unreachable!("only POST and DELETE are used"),
    }
    .set("Authorization", &format!("Bearer {}", settings.token));
    let response = match body {
        Some(body) => request
            .set("Content-Type", "application/json")
            .send_json(body),
        None => request.call(),
    };
    match response {
        Ok(response) if (200..300).contains(&response.status()) => {
            ensure!(
                response_json(response)?["result"] == "ok",
                "{confirm_error}"
            );
            Ok(())
        }
        Ok(response) => Err(http_status_error(response.status())),
        Err(ureq::Error::Status(404, _)) if method == "DELETE" => Ok(()),
        Err(error) => Err(http_error(error)),
    }
}

fn post_json_with(
    settings: &Settings,
    path: &str,
    body: serde_json::Value,
    status_err: fn(u16) -> anyhow::Error,
) -> Result<serde_json::Value> {
    let url = api_url(settings, path)?;
    let response = client()?
        .post(&url)
        .set("Authorization", &format!("Bearer {}", settings.token))
        .set("Content-Type", "application/json")
        .send_json(body)
        .map_err(|error| match error {
            ureq::Error::Status(code, _) => status_err(code),
            ureq::Error::Transport(_) => anyhow!("Home Assistant request failed"),
        })?;
    if !(200..300).contains(&response.status()) {
        return Err(status_err(response.status()));
    }
    response_json(response)
}

fn list_config_entries(settings: &Settings, domain: &str) -> Result<Vec<String>> {
    let entries = get_json(settings, "config/config_entries/entry")?;
    let entries = entries
        .as_array()
        .context("Invalid Home Assistant config entries response")?;
    Ok(entries
        .iter()
        .filter(|entry| entry["domain"] == domain)
        .filter_map(|entry| entry["entry_id"].as_str())
        .map(str::to_owned)
        .collect())
}

fn config_entry_exists(settings: &Settings, domain: &str, entry_id: &str) -> Result<bool> {
    checked_entry_id(&serde_json::Value::String(entry_id.to_owned()), "entry")?;
    Ok(list_config_entries(settings, domain)?
        .iter()
        .any(|id| id == entry_id))
}

fn delete_config_entry(
    settings: &Settings,
    domain: &str,
    entry_id: &str,
    status_err: fn(u16) -> anyhow::Error,
) -> Result<()> {
    if !config_entry_exists(settings, domain, entry_id)? {
        return Ok(());
    }
    let path = format!("config/config_entries/entry/{entry_id}");
    let response = client()?
        .delete(&api_url(settings, &path)?)
        .set("Authorization", &format!("Bearer {}", settings.token))
        .call();
    match response {
        Ok(response) if (200..300).contains(&response.status()) => Ok(()),
        Ok(response) => Err(status_err(response.status())),
        Err(ureq::Error::Status(404, _)) => Ok(()),
        Err(ureq::Error::Status(code, _)) => Err(status_err(code)),
        Err(ureq::Error::Transport(_)) => Err(anyhow!("Home Assistant request failed")),
    }
}

fn checked_entry_id<'a>(value: &'a serde_json::Value, kind: &str) -> Result<&'a str> {
    const MAX_ENTRY_ID: usize = 128;
    let id = value
        .as_str()
        .ok_or_else(|| anyhow!("Home Assistant returned an invalid {kind} ID"))?;
    ensure!(
        !id.is_empty()
            && id.len() <= MAX_ENTRY_ID
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "Home Assistant returned an invalid {kind} ID"
    );
    Ok(id)
}

fn checked_node(node: &str, error: &str) -> Result<()> {
    const MAX_NODE: usize = 64;
    ensure!(
        !node.is_empty()
            && node.len() <= MAX_NODE
            && node.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "{error}"
    );
    Ok(())
}

fn read_registration_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("registration");
            Ok(Some(
                serde_json::from_slice(&bytes).with_context(|| format!("Invalid {name}"))?,
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn response_json(response: ureq::Response) -> Result<serde_json::Value> {
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_RESPONSE + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_RESPONSE,
        "Home Assistant response is too large"
    );
    serde_json::from_slice(&bytes).context("Invalid Home Assistant response")
}

pub fn entities(settings: &Settings) -> Result<Vec<Entity>> {
    serde_json::from_value(get_json(settings, "states")?).context("Invalid Home Assistant entities")
}

pub fn entity_state(settings: &Settings, entity_id: &str) -> Result<Entity> {
    let _ = validate_entity_id(entity_id)?;
    let path = format!("states/{entity_id}");
    serde_json::from_value(get_json(settings, &path)?).context("Invalid Home Assistant entity")
}

pub fn execute(settings: &Settings, entity_id: &str, action: Action) -> Result<Option<String>> {
    let domain = validate_entity_id(entity_id)?;
    ensure!(
        Action::for_domain(domain).contains(&action),
        "Action is not supported for this entity"
    );
    if action == Action::Read {
        let path = format!("states/{}", entity_id);
        let entity: Entity = serde_json::from_value(get_json(settings, &path)?)
            .context("Invalid Home Assistant entity")?;
        let unit = entity.attributes["unit_of_measurement"]
            .as_str()
            .unwrap_or("");
        return Ok(Some(if unit.is_empty() {
            entity.state
        } else {
            format!("{} {unit}", entity.state)
        }));
    }
    let (service, extra) = match action {
        Action::On => ("turn_on", serde_json::Value::Null),
        Action::Off => ("turn_off", serde_json::Value::Null),
        Action::Toggle => ("toggle", serde_json::Value::Null),
        Action::Press => ("press", serde_json::Value::Null),
        Action::Activate => ("turn_on", serde_json::Value::Null),
        Action::Run => ("turn_on", serde_json::Value::Null),
        Action::Trigger => ("trigger", serde_json::json!({"skip_condition": false})),
        Action::Read => unreachable!(),
    };
    let url = api_url(settings, &format!("services/{domain}/{service}"))?;
    let mut body = serde_json::Map::from_iter([(
        "entity_id".into(),
        serde_json::Value::String(entity_id.into()),
    )]);
    if let Some(extra) = extra.as_object() {
        body.extend(extra.clone());
    }
    let response = client()?
        .post(&url)
        .set("Authorization", &format!("Bearer {}", settings.token))
        .set("Content-Type", "application/json")
        .send_json(serde_json::Value::Object(body))
        .map_err(http_error)?;
    if !(200..300).contains(&response.status()) {
        return Err(http_status_error(response.status()));
    }
    drop(response);
    Ok(None)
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

enum RestProbe {
    Connected,
    AuthFailed,
    Offline,
}

fn probe_rest_status(settings: &Settings) -> RestProbe {
    let Ok(agent) = client() else {
        return RestProbe::Offline;
    };
    let Ok(url) = api_url(settings, "") else {
        return RestProbe::Offline;
    };
    match agent
        .get(&url)
        .set("Authorization", &format!("Bearer {}", settings.token))
        .call()
    {
        Ok(response) if (200..300).contains(&response.status()) => RestProbe::Connected,
        Ok(response) if matches!(response.status(), 401 | 403) => RestProbe::AuthFailed,
        Err(ureq::Error::Status(401 | 403, _)) => RestProbe::AuthFailed,
        _ => RestProbe::Offline,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntityStateUpdate {
    pub entity_id: String,
    pub state: String,
    pub unit: Option<String>,
    pub friendly_name: Option<String>,
    pub device_class: Option<String>,
    pub updated_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchEvent {
    Status(HaStatus),
    EntityStates(Vec<EntityStateUpdate>),
}

pub struct HaWatch {
    cancel: Arc<AtomicBool>,
    worker: thread::Thread,
}

impl HaWatch {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn start(settings: Settings, mut report: impl FnMut(HaStatus) + Send + 'static) -> Self {
        Self::start_with_entities(settings, Vec::new(), move |event| {
            if let WatchEvent::Status(status) = event {
                report(status);
            }
        })
    }

    pub fn start_with_entities(
        settings: Settings,
        watched_entities: Vec<String>,
        mut report: impl FnMut(WatchEvent) + Send + 'static,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let worker = thread::spawn(move || {
            let mut previous = None;
            let mut emit = |event: WatchEvent| {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                match event {
                    WatchEvent::Status(status) => {
                        if previous != Some(status) {
                            previous = Some(status);
                            report(WatchEvent::Status(status));
                        }
                    }
                    WatchEvent::EntityStates(updates) if !updates.is_empty() => {
                        report(WatchEvent::EntityStates(updates));
                    }
                    WatchEvent::EntityStates(_) => {}
                }
            };
            while !stop.load(Ordering::Acquire) {
                let mut status = HaStatus::Connecting;
                if let Err(error) = watch_once(&settings, &watched_entities, &stop, &mut |event| {
                    if let WatchEvent::Status(next) = event {
                        status = next;
                    }
                    emit(event);
                }) {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if status == HaStatus::AuthenticationFailed {
                        emit(WatchEvent::Status(HaStatus::AuthenticationFailed));
                        thread::park_timeout(Duration::from_secs(5));
                        continue;
                    }
                    match probe_rest_status(&settings) {
                        RestProbe::Connected => {
                            emit(WatchEvent::Status(HaStatus::Connected));
                            let retry_ws_at = Instant::now() + Duration::from_secs(30);
                            while !stop.load(Ordering::Acquire) && Instant::now() < retry_ws_at {
                                thread::park_timeout(Duration::from_secs(5));
                                if stop.load(Ordering::Acquire) {
                                    break;
                                }
                                match probe_rest_status(&settings) {
                                    RestProbe::Connected => {
                                        emit(WatchEvent::Status(HaStatus::Connected))
                                    }
                                    RestProbe::AuthFailed => {
                                        emit(WatchEvent::Status(HaStatus::AuthenticationFailed));
                                        break;
                                    }
                                    RestProbe::Offline => {
                                        emit(WatchEvent::Status(HaStatus::Offline));
                                        break;
                                    }
                                }
                            }
                            continue;
                        }
                        RestProbe::AuthFailed => {
                            emit(WatchEvent::Status(HaStatus::AuthenticationFailed));
                            thread::park_timeout(Duration::from_secs(5));
                            continue;
                        }
                        RestProbe::Offline => {
                            let next_status = if error.downcast_ref::<HaOffline>().is_some()
                                || status == HaStatus::Connecting
                            {
                                HaStatus::Offline
                            } else {
                                status
                            };
                            emit(WatchEvent::Status(next_status));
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

impl Drop for HaWatch {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.worker.unpark();
    }
}

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

#[derive(Debug)]
struct HaOffline;

impl std::fmt::Display for HaOffline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Home Assistant is unreachable")
    }
}

impl std::error::Error for HaOffline {}

fn ws_error(error: tungstenite::Error) -> anyhow::Error {
    use tungstenite::Error;
    match error {
        Error::Io(_)
        | Error::ConnectionClosed
        | Error::AlreadyClosed
        | Error::Protocol(tungstenite::error::ProtocolError::ResetWithoutClosingHandshake) => {
            anyhow!(HaOffline)
        }
        Error::Http(response) if response.status().is_server_error() => anyhow!(HaOffline),
        _ => anyhow!("Home Assistant WebSocket exchange failed"),
    }
}

fn connect_ws(settings: &Settings, stop: &AtomicBool) -> Result<Socket> {
    connect_ws_with_limit(settings, stop, MAX_WS_MESSAGE)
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
    tcp.set_write_timeout(Some(write))
}

fn connect_ws_with_limit(
    settings: &Settings,
    stop: &AtomicBool,
    max_message: usize,
) -> Result<Socket> {
    let mut url = validate(settings)?;
    let secure = url.scheme() == "https";
    url.set_scheme(if secure { "wss" } else { "ws" })
        .map_err(|_| anyhow!("Invalid Home Assistant URL"))?;
    let prefix = url.path().trim_end_matches('/').to_owned();
    url.set_path(&format!("{prefix}/api/websocket"));
    let connect_deadline = Instant::now() + REST_TIMEOUT;
    let mut tcp = None;
    for address in interleave_addrs(url.socket_addrs(|| None).context(HaOffline)?) {
        let remaining = connect_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stop.load(Ordering::Acquire) {
            break;
        }
        if let Ok(stream) = TcpStream::connect_timeout(&address, remaining.min(IO_TIMEOUT)) {
            tcp = Some(stream);
            break;
        }
    }
    let tcp = tcp.context(HaOffline)?;
    tcp.set_read_timeout(Some(REST_TIMEOUT))?;
    tcp.set_write_timeout(Some(REST_TIMEOUT))?;
    let mut request = url.as_str().into_client_request()?;
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", settings.token))?,
    );
    request.headers_mut().insert(
        "User-Agent",
        HeaderValue::from_static(concat!("HexaAgent/", env!("CARGO_PKG_VERSION"))),
    );
    let config = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(max_message))
        .max_frame_size(Some(max_message));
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
            tungstenite::HandshakeError::Interrupted(_) => anyhow!(HaOffline),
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

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn parse_ha_state_object(entity_id: &str, obj: &serde_json::Value) -> Option<EntityStateUpdate> {
    let state = obj["state"].as_str()?.to_owned();
    let attrs = &obj["attributes"];
    let unit = attrs["unit_of_measurement"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let friendly_name = attrs["friendly_name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let device_class = attrs["device_class"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(EntityStateUpdate {
        entity_id: entity_id.to_owned(),
        state,
        unit,
        friendly_name,
        device_class,
        updated_at: unix_now_secs(),
    })
}

fn apply_compressed_entity_event(
    event: &serde_json::Value,
    cache: &mut std::collections::HashMap<String, EntityStateUpdate>,
) -> Vec<EntityStateUpdate> {
    let mut updates = Vec::new();
    let now = unix_now_secs();
    if let Some(added) = event["a"].as_object() {
        for (entity_id, payload) in added {
            let state = payload["s"].as_str().unwrap_or("unknown").to_owned();
            let attrs = &payload["a"];
            let updated_at = payload["lu"].as_f64().map_or(now, |ts| ts.max(0.0) as u64);
            let update = EntityStateUpdate {
                entity_id: entity_id.clone(),
                state,
                unit: attrs["unit_of_measurement"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                friendly_name: attrs["friendly_name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                device_class: attrs["device_class"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                updated_at,
            };
            cache.insert(entity_id.clone(), update.clone());
            updates.push(update);
        }
    }
    if let Some(changed) = event["c"].as_object() {
        for (entity_id, diff) in changed {
            let entry = cache
                .entry(entity_id.clone())
                .or_insert_with(|| EntityStateUpdate {
                    entity_id: entity_id.clone(),
                    state: "unknown".into(),
                    unit: None,
                    friendly_name: None,
                    device_class: None,
                    updated_at: now,
                });
            if let Some(plus) = diff.get("+") {
                if let Some(state) = plus["s"].as_str() {
                    entry.state = state.to_owned();
                }
                if let Some(lu) = plus["lu"].as_f64() {
                    entry.updated_at = lu.max(0.0) as u64;
                } else {
                    entry.updated_at = now;
                }
                if let Some(attrs) = plus.get("a").and_then(serde_json::Value::as_object) {
                    if let Some(v) = attrs.get("unit_of_measurement") {
                        entry.unit = v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
                    }
                    if let Some(v) = attrs.get("friendly_name") {
                        entry.friendly_name =
                            v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
                    }
                    if let Some(v) = attrs.get("device_class") {
                        entry.device_class =
                            v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
                    }
                }
            }
            if let Some(removed_attrs) = diff
                .get("-")
                .and_then(|minus| minus.get("a"))
                .and_then(serde_json::Value::as_array)
            {
                for attr in removed_attrs.iter().filter_map(serde_json::Value::as_str) {
                    match attr {
                        "unit_of_measurement" => entry.unit = None,
                        "friendly_name" => entry.friendly_name = None,
                        "device_class" => entry.device_class = None,
                        _ => {}
                    }
                }
            }
            updates.push(entry.clone());
        }
    }
    if let Some(removed) = event["r"].as_array() {
        for entity_id in removed.iter().filter_map(serde_json::Value::as_str) {
            cache.remove(entity_id);
            updates.push(EntityStateUpdate {
                entity_id: entity_id.to_owned(),
                state: "unavailable".into(),
                unit: None,
                friendly_name: None,
                device_class: None,
                updated_at: now,
            });
        }
    }
    updates
}

fn watch_once(
    settings: &Settings,
    watched_entities: &[String],
    stop: &AtomicBool,
    report: &mut impl FnMut(WatchEvent),
) -> Result<()> {
    let mut socket = connect_ws(settings, stop)?;
    set_socket_timeouts(&socket, WS_POLL_TIMEOUT, IO_TIMEOUT)?;
    let watched_set: std::collections::BTreeSet<&str> =
        watched_entities.iter().map(String::as_str).collect();
    let mut compressed_cache = std::collections::HashMap::new();
    let mut last_activity = Instant::now();
    let initial_deadline = Instant::now() + REST_TIMEOUT;
    let mut next_ping_id = 10u64;
    let mut ping_sent_at: Option<Instant> = None;
    let mut authentication_sent = false;
    let mut initialized = false;
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        if !initialized && Instant::now() >= initial_deadline {
            bail!(HaOffline);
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
                    ensure!(Instant::now() < initial_deadline, HaOffline);
                    continue;
                }
                ensure!(last_activity.elapsed() < WS_LIVENESS_TIMEOUT, HaOffline);
                if last_activity.elapsed() >= WS_PING_INTERVAL && ping_sent_at.is_none() {
                    ws_send(
                        &mut socket,
                        serde_json::json!({"id": next_ping_id, "type": "ping"}),
                    )?;
                    next_ping_id = next_ping_id.wrapping_add(1).max(10);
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
            Message::Close(_) => bail!(HaOffline),
            _ => continue,
        };
        let value: serde_json::Value =
            serde_json::from_str(&text).context("Invalid Home Assistant WebSocket message")?;
        match value["type"].as_str().unwrap_or("") {
            "auth_required" if !authentication_sent => {
                ws_send(
                    &mut socket,
                    serde_json::json!({"type":"auth", "access_token":settings.token}),
                )?;
                authentication_sent = true;
            }
            "auth_ok" if authentication_sent && !initialized => {
                report(WatchEvent::Status(HaStatus::Connected));
                initialized = true;
                if !watched_entities.is_empty() {
                    ws_send(
                        &mut socket,
                        serde_json::json!({
                            "id": 1,
                            "type": "subscribe_entities",
                            "entity_ids": watched_entities,
                        }),
                    )?;
                }
            }
            "auth_invalid" => {
                report(WatchEvent::Status(HaStatus::AuthenticationFailed));
                bail!("Home Assistant authentication failed");
            }
            "result" => {
                let id = value["id"].as_u64().unwrap_or(0);
                if id == 1 && value["success"].as_bool() == Some(false) && !watched_set.is_empty() {
                    // Older Home Assistant fallback without `subscribe_entities`.
                    ws_send(
                        &mut socket,
                        serde_json::json!({"id": 2, "type": "get_states"}),
                    )?;
                    ws_send(
                        &mut socket,
                        serde_json::json!({
                            "id": 3,
                            "type": "subscribe_events",
                            "event_type": "state_changed",
                        }),
                    )?;
                } else if id == 2
                    && let Some(states) = value["result"].as_array()
                {
                    let updates: Vec<_> = states
                        .iter()
                        .filter_map(|item| {
                            let entity_id = item["entity_id"].as_str()?;
                            if !watched_set.contains(entity_id) {
                                return None;
                            }
                            parse_ha_state_object(entity_id, item)
                        })
                        .collect();
                    if !updates.is_empty() {
                        report(WatchEvent::EntityStates(updates));
                    }
                }
            }
            "event" => {
                let id = value["id"].as_u64().unwrap_or(0);
                if id == 1 {
                    let updates =
                        apply_compressed_entity_event(&value["event"], &mut compressed_cache);
                    if !updates.is_empty() {
                        report(WatchEvent::EntityStates(updates));
                    }
                } else if id == 3
                    && let Some(data) = value.get("event").and_then(|e| e.get("data"))
                    && let Some(entity_id) = data["entity_id"].as_str()
                    && watched_set.contains(entity_id)
                {
                    let update =
                        if let Some(new_state) = data.get("new_state").filter(|v| v.is_object()) {
                            parse_ha_state_object(entity_id, new_state)
                        } else {
                            Some(EntityStateUpdate {
                                entity_id: entity_id.to_owned(),
                                state: "unavailable".into(),
                                unit: None,
                                friendly_name: None,
                                device_class: None,
                                updated_at: unix_now_secs(),
                            })
                        };
                    if let Some(update) = update {
                        report(WatchEvent::EntityStates(vec![update]));
                    }
                }
            }
            _ => {}
        }
    }
}

struct RegistryRpc {
    socket: Socket,
    next_id: u64,
}

impl RegistryRpc {
    fn connect(settings: &Settings) -> Result<Self> {
        let stop = AtomicBool::new(false);
        let mut socket = connect_ws_with_limit(settings, &stop, MAX_REGISTRY_WS_MESSAGE)?;
        if Self::read_json(&mut socket)?["type"] != "auth_required" {
            bail!("Unexpected Home Assistant WebSocket greeting");
        }
        ws_send(
            &mut socket,
            serde_json::json!({"type": "auth", "access_token": settings.token}),
        )?;
        if Self::read_json(&mut socket)?["type"] != "auth_ok" {
            bail!("Home Assistant WebSocket authentication failed");
        }
        Ok(Self { socket, next_id: 1 })
    }

    fn read_json(socket: &mut Socket) -> Result<serde_json::Value> {
        loop {
            match socket.read().map_err(ws_error)? {
                Message::Text(text) => {
                    return serde_json::from_str(&text)
                        .context("Invalid Home Assistant WebSocket message");
                }
                Message::Ping(data) => socket.send(Message::Pong(data)).map_err(ws_error)?,
                Message::Pong(_) => {}
                Message::Close(_) => bail!("Home Assistant WebSocket closed"),
                _ => {}
            }
        }
    }

    fn call(&mut self, mut req: serde_json::Value) -> Result<serde_json::Value> {
        let id = self.next_id;
        self.next_id += 1;
        req["id"] = serde_json::json!(id);
        ws_send(&mut self.socket, req)?;
        loop {
            let msg = Self::read_json(&mut self.socket)?;
            if msg["type"] == "result" && msg["id"] == id {
                return Ok(msg);
            }
        }
    }
}

struct MqttRegistryDevice {
    id: String,
    config_entries: Vec<String>,
}

struct MqttRegistryEntity {
    entity_id: String,
    domain: String,
    unique_id: String,
}

struct MqttRegistryTargets {
    devices: Vec<MqttRegistryDevice>,
    entities: Vec<MqttRegistryEntity>,
}

fn collect_mqtt_registry_targets(
    rpc: &mut RegistryRpc,
    nodes: &std::collections::BTreeSet<String>,
) -> Result<MqttRegistryTargets> {
    let idents: std::collections::BTreeSet<String> =
        nodes.iter().map(|n| format!("hexa_agent_{n}")).collect();
    let prefixes: Vec<String> = nodes.iter().map(|n| format!("hexa_agent_{n}_")).collect();

    let mut devices = Vec::new();
    let mut device_ids = std::collections::BTreeSet::new();
    let dev_resp = rpc.call(serde_json::json!({"type": "config/device_registry/list"}))?;
    if let Some(list) = dev_resp["result"].as_array() {
        for dev in list {
            let matches_node = dev["identifiers"].as_array().is_some_and(|pairs| {
                pairs.iter().any(|pair| {
                    pair.as_array().is_some_and(|arr| {
                        arr.len() == 2
                            && arr[0].as_str() == Some("mqtt")
                            && arr[1].as_str().is_some_and(|id| idents.contains(id))
                    })
                })
            });
            if matches_node && let Some(id) = dev["id"].as_str() {
                let config_entries = dev["config_entries"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(serde_json::Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                device_ids.insert(id.to_owned());
                devices.push(MqttRegistryDevice {
                    id: id.to_owned(),
                    config_entries,
                });
            }
        }
    }

    let mut entities = Vec::new();
    let ent_resp = rpc.call(serde_json::json!({"type": "config/entity_registry/list"}))?;
    if let Some(list) = ent_resp["result"].as_array() {
        for ent in list {
            if ent["platform"].as_str() != Some("mqtt") {
                continue;
            }
            let Some(entity_id) = ent["entity_id"].as_str() else {
                continue;
            };
            let unique_id = ent["unique_id"].as_str().unwrap_or("");
            let on_device = ent["device_id"]
                .as_str()
                .is_some_and(|id| device_ids.contains(id));
            let matches_uid =
                idents.contains(unique_id) || prefixes.iter().any(|p| unique_id.starts_with(p));
            if on_device || matches_uid {
                let domain = entity_id.split_once('.').map_or("", |(d, _)| d);
                entities.push(MqttRegistryEntity {
                    entity_id: entity_id.to_owned(),
                    domain: domain.to_owned(),
                    unique_id: unique_id.to_owned(),
                });
            }
        }
    }

    Ok(MqttRegistryTargets { devices, entities })
}

pub(crate) fn inspect_mqtt_discovery_topics(
    settings: &Settings,
    nodes: &std::collections::BTreeSet<String>,
) -> Result<Vec<String>> {
    if !settings.configured() || nodes.is_empty() {
        return Ok(Vec::new());
    }
    let mut rpc = RegistryRpc::connect(settings)?;
    let targets = collect_mqtt_registry_targets(&mut rpc, nodes)?;
    let mut topics = Vec::new();
    for ent in targets.entities {
        if !ent.domain.is_empty()
            && !ent.unique_id.is_empty()
            && ent
                .unique_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            topics.push(format!(
                "homeassistant/{}/{}/config",
                ent.domain, ent.unique_id
            ));
        }
    }
    Ok(topics)
}

pub(crate) fn purge_mqtt_registry(
    settings: &Settings,
    nodes: &std::collections::BTreeSet<String>,
) -> Result<()> {
    if !settings.configured() || nodes.is_empty() {
        return Ok(());
    }
    let mut rpc = RegistryRpc::connect(settings)?;
    let targets = collect_mqtt_registry_targets(&mut rpc, nodes)?;
    for ent in targets.entities {
        let _ = rpc.call(serde_json::json!({
            "type": "config/entity_registry/remove",
            "entity_id": ent.entity_id,
        }));
    }
    for dev in targets.devices {
        let removed = rpc
            .call(serde_json::json!({
                "type": "config/device_registry/remove",
                "device_id": dev.id,
            }))
            .is_ok_and(|resp| resp["success"] == true);
        if !removed {
            // Fall back to the pre-2026 command on older Home Assistant releases.
            for config_entry_id in dev.config_entries {
                let _ = rpc.call(serde_json::json!({
                    "type": "config/device_registry/remove_config_entry",
                    "config_entry_id": config_entry_id,
                    "device_id": dev.id,
                }));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_rejects_credentials_and_query() {
        assert!(parse_url("http://ha.local:8123").is_ok());
        assert!(parse_url("http://user:pass@ha.local").is_err());
        assert!(parse_url("user:pass@ha.local:8123").is_err());
        assert!(parse_url("https://ha.local/path?q=x").is_err());
        assert!(parse_url("ftp://ha.local").is_err());
    }

    #[test]
    fn server_addresses_infer_a_scheme_and_preserve_explicit_urls() -> Result<()> {
        for (address, expected) in [
            (" 192.168.0.200:8123 ", "http://192.168.0.200:8123/"),
            (
                "homeassistant.local:8123",
                "http://homeassistant.local:8123/",
            ),
            ("[fd00::1]:8123", "http://[fd00::1]:8123/"),
            ("ha.local:443", "https://ha.local/"),
            ("ha.example.com/gateway", "https://ha.example.com/gateway"),
            ("ha.example.com:80", "https://ha.example.com:80/"),
            ("https://ha.local:8123", "https://ha.local:8123/"),
            ("http://ha.example.com", "http://ha.example.com/"),
        ] {
            assert_eq!(parse_url(address)?.as_str(), expected, "{address}");
        }
        Ok(())
    }

    #[test]
    fn entity_ids_are_path_safe() {
        assert_eq!(
            validate_entity_id("binary_sensor.front_door").unwrap(),
            "binary_sensor"
        );
        for invalid in [
            "sensor.",
            ".sensor",
            "sensor.bad/name",
            "sensor.bad?x",
            "Sensor.name",
            "sensor.a.b",
        ] {
            assert!(validate_entity_id(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn discovers_entities_and_sends_one_authenticated_shortcut_action() -> Result<()> {
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
        };

        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        let server = thread::spawn(move || -> Result<()> {
            for expected in ["GET /api/states", "POST /api/services/automation/trigger"] {
                let (mut stream, _) = listener.accept()?;
                stream.set_read_timeout(Some(IO_TIMEOUT))?;
                let mut request = BufReader::new(&mut stream);
                let mut line = String::new();
                request.read_line(&mut line)?;
                assert!(line.starts_with(expected));
                let mut authorized = false;
                let mut content_length = 0;
                loop {
                    line.clear();
                    if request.read_line(&mut line)? == 0 || line == "\r\n" {
                        break;
                    }
                    let header = line.trim().to_ascii_lowercase();
                    authorized |= header == "authorization: bearer test-token";
                    if let Some(value) = header.strip_prefix("content-length:") {
                        content_length = value.trim().parse()?;
                    }
                }
                assert!(authorized);
                let mut bytes = vec![0; content_length];
                request.read_exact(&mut bytes)?;
                let body = if expected.starts_with("POST") {
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&bytes)?,
                        serde_json::json!({"entity_id": "automation.evening", "skip_condition": false})
                    );
                    "[]"
                } else {
                    r#"[{"entity_id":"sensor.temp","state":"21","attributes":{"friendly_name":"Temperature"}}]"#
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            }
            Ok(())
        });
        let settings = Settings {
            url: addr.to_string(),
            token: "test-token".into(),
            ..Settings::default()
        };
        let result = entities(&settings)?;
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name(), "Temperature");
        assert_eq!(
            execute(&settings, "automation.evening", Action::Trigger)?,
            None
        );
        server.join().expect("HTTP fixture thread")?;
        Ok(())
    }

    #[test]
    fn http_status_errors_are_actionable_without_response_text() {
        assert!(
            http_status_error(401)
                .to_string()
                .contains("long-lived access token")
        );
        assert!(
            http_status_error(302)
                .to_string()
                .contains("final server URL")
        );
        assert!(!http_status_error(500).to_string().contains("token"));
    }

    #[test]
    fn connection_status_without_door_or_mqtt() -> Result<()> {
        use serde_json::json;
        use std::{net::TcpListener, sync::mpsc};

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let (disconnect, wait_for_disconnect) = mpsc::channel();
        let mock = thread::spawn(move || -> Result<()> {
            let (stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(IO_TIMEOUT))?;
            let mut socket = tungstenite::accept(stream)?;
            socket.send(Message::Text(
                json!({"type":"auth_required"}).to_string().into(),
            ))?;
            let auth: serde_json::Value = serde_json::from_str(socket.read()?.to_text()?)?;
            assert_eq!(auth, json!({"type":"auth", "access_token":"fixture-token"}));
            socket.send(Message::Text(json!({"type":"auth_ok"}).to_string().into()))?;
            wait_for_disconnect.recv_timeout(IO_TIMEOUT)?;
            socket.close(None)?;
            Ok(())
        });
        let (tx, rx) = mpsc::channel();
        let watch = HaWatch::start(
            Settings {
                url,
                token: "fixture-token".into(),
                ..Settings::default()
            },
            move |status| {
                let _ = tx.send(status);
            },
        );
        assert_eq!(rx.recv_timeout(IO_TIMEOUT)?, HaStatus::Connected);
        disconnect.send(())?;
        assert_eq!(rx.recv_timeout(IO_TIMEOUT)?, HaStatus::Offline);
        drop(watch);
        mock.join().expect("Home Assistant fixture panicked")?;
        Ok(())
    }

    fn run_ws_auth_test(
        auth_reply: serde_json::Value,
        expect_token: Option<&str>,
        stop_on_first: bool,
    ) -> Result<(HaStatus, Result<()>)> {
        use serde_json::json;
        use std::{net::TcpListener, sync::mpsc};

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let expected = expect_token.map(str::to_owned);
        let mock = thread::spawn(move || -> Result<()> {
            let (stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut socket = tungstenite::accept(stream)?;
            socket.send(Message::Text(
                json!({"type": "auth_required", "ha_version": "2024.1"})
                    .to_string()
                    .into(),
            ))?;
            let auth_frame = socket.read()?;
            if let Some(expected_token) = expected {
                let auth: serde_json::Value = serde_json::from_str(auth_frame.to_text()?)?;
                assert_eq!(auth["type"], "auth");
                assert_eq!(auth["access_token"], expected_token);
            }
            socket.send(Message::Text(auth_reply.to_string().into()))?;
            loop {
                match socket.read() {
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(Message::Ping(data)) => {
                        let _ = socket.send(Message::Pong(data));
                    }
                    Ok(_) => {}
                }
            }
            Ok(())
        });
        let settings = Settings {
            url: format!("http://127.0.0.1:{port}"),
            token: "test-token-abc".into(),
            ..Settings::default()
        };
        let (tx, rx) = mpsc::channel::<HaStatus>();
        let stop = AtomicBool::new(false);
        let result = watch_once(&settings, &[], &stop, &mut |event| {
            if let WatchEvent::Status(status) = event {
                let _ = tx.send(status);
                if stop_on_first {
                    stop.store(true, Ordering::Release);
                }
            }
        });
        let status = rx.recv_timeout(Duration::from_secs(3))?;
        mock.join().expect("HA mock server panicked")?;
        Ok((status, result))
    }

    #[test]
    fn ha_websocket_authenticates_and_reports_connected() -> Result<()> {
        let (status, result) = run_ws_auth_test(
            serde_json::json!({"type": "auth_ok", "ha_version": "2024.1"}),
            Some("test-token-abc"),
            true,
        )?;
        assert_eq!(status, HaStatus::Connected);
        match result {
            Ok(()) => {}
            Err(ref e) if e.downcast_ref::<HaOffline>().is_some() => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }

    #[test]
    fn ha_websocket_reports_auth_failure() -> Result<()> {
        let (status, _result) = run_ws_auth_test(
            serde_json::json!({"type": "auth_invalid", "message": "Invalid password"}),
            None,
            false,
        )?;
        assert_eq!(status, HaStatus::AuthenticationFailed);
        Ok(())
    }

    #[test]
    fn settings_store_token_in_keychain_and_migrate_legacy_files() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "mic-ha-keychain-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");
        let result = (|| -> Result<()> {
            let settings = Settings {
                url: "https://ha.example.com".into(),
                token: "secret-ha-token".into(),
                ..Settings::default()
            };
            settings.save(&path)?;
            let raw: serde_json::Value = serde_json::from_slice(&fs::read(Settings::file(&path))?)?;
            assert_eq!(raw["token"], "");
            let loaded = Settings::load(&path)?;
            assert_eq!(loaded.token, "secret-ha-token");

            // Clearing the token removes it from the keychain.
            let cleared = Settings {
                url: String::new(),
                token: String::new(),
                ..Settings::default()
            };
            cleared.save(&path)?;
            assert!(Settings::load(&path)?.token.is_empty());

            // Legacy JSON files with inline tokens still load when keychain is empty.
            fs::write(
                Settings::file(&path),
                r#"{"url":"https://ha.example.com","token":"legacy-inline-token"}"#,
            )?;
            assert_eq!(Settings::load(&path)?.token, "legacy-inline-token");

            // Saving settings while keychain read is transiently locked preserves the stored token.
            let stored = Settings {
                url: "https://ha.example.com".into(),
                token: "preserved-ha-token".into(),
                ..Settings::default()
            };
            stored.save(&path)?;
            crate::keychain::set_test_get_locked("home-assistant-token", true);
            let mut locked = Settings::load(&path)?;
            assert!(locked.token.is_empty());
            assert!(locked.token_locked);
            locked.url = String::new();
            locked.save(&path)?;
            crate::keychain::set_test_get_locked("home-assistant-token", false);
            assert_eq!(
                crate::keychain::get("home-assistant-token")?.as_deref(),
                Some("preserved-ha-token")
            );
            Ok(())
        })();
        crate::keychain::set_test_get_locked("home-assistant-token", false);
        let _ = crate::keychain::delete("home-assistant-token");
        let _ = fs::remove_dir_all(dir);
        result
    }

    #[test]
    fn interleave_addrs_prevents_ipv6_from_starving_ipv4() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
        let v6_a = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443);
        let v6_b = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
            443,
        );
        let v4_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443);
        assert_eq!(
            interleave_addrs(vec![v6_a, v6_b, v4_a]),
            vec![v4_a, v6_a, v6_b]
        );
    }

    #[test]
    fn door_watch_falls_back_to_rest_when_websocket_is_rejected() -> Result<()> {
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
            sync::mpsc,
        };

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", listener.local_addr()?);
        let (done_tx, done_rx) = mpsc::channel();
        let mock = thread::spawn(move || -> Result<()> {
            for _ in 0..8 {
                let (mut stream, _) = listener.accept()?;
                stream.set_read_timeout(Some(IO_TIMEOUT))?;
                let mut reader = BufReader::new(stream.try_clone()?);
                let mut line = String::new();
                reader.read_line(&mut line)?;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header)? == 0 || header == "\r\n" {
                        break;
                    }
                }
                if line.starts_with("GET /api/websocket ") {
                    write!(
                        stream,
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )?;
                } else if line.starts_with("GET /api/ ") {
                    let body = r#"{"message":"API running."}"#;
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )?;
                    let _ = done_tx.send(());
                    break;
                }
            }
            Ok(())
        });

        let (tx, rx) = mpsc::channel();
        let watch = HaWatch::start(
            Settings {
                url,
                token: "fixture-token".into(),
                ..Settings::default()
            },
            move |status| {
                let _ = tx.send(status);
            },
        );
        assert_eq!(rx.recv_timeout(IO_TIMEOUT)?, HaStatus::Connected);
        done_rx.recv_timeout(IO_TIMEOUT)?;
        drop(watch);
        mock.join().expect("Home Assistant REST fallback mock")?;
        Ok(())
    }

    #[test]
    fn compressed_entity_events_track_add_change_and_remove() {
        let mut cache = std::collections::HashMap::new();
        let added = serde_json::json!({
            "a": {
                "sensor.office_temp": {
                    "s": "22.4",
                    "a": {
                        "unit_of_measurement": "°C",
                        "friendly_name": "Office Temp",
                        "device_class": "temperature"
                    },
                    "lu": 1700000000.5
                }
            }
        });
        let u1 = apply_compressed_entity_event(&added, &mut cache);
        assert_eq!(u1.len(), 1);
        assert_eq!(u1[0].state, "22.4");
        assert_eq!(u1[0].unit.as_deref(), Some("°C"));
        assert_eq!(u1[0].updated_at, 1_700_000_000);

        let changed = serde_json::json!({
            "c": {
                "sensor.office_temp": {
                    "+": { "s": "23.1", "lu": 1700000060.0 }
                }
            }
        });
        let u2 = apply_compressed_entity_event(&changed, &mut cache);
        assert_eq!(u2.len(), 1);
        assert_eq!(u2[0].state, "23.1");
        assert_eq!(u2[0].unit.as_deref(), Some("°C"));
        assert_eq!(u2[0].device_class.as_deref(), Some("temperature"));

        let removed = serde_json::json!({ "r": ["sensor.office_temp"] });
        let u3 = apply_compressed_entity_event(&removed, &mut cache);
        assert_eq!(u3.len(), 1);
        assert_eq!(u3[0].state, "unavailable");
    }
}
