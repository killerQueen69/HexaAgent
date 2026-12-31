//! Authenticated localhost HTTP/1.1 bridge for native OS widget extensions and CLI.

use super::{ExecuteAction, WidgetKind, WidgetStore, bridge_file, ensure_widgets_dir};
use crate::{logging::log, worker_permit::WorkerPermit};
#[cfg(windows)]
use anyhow::bail;
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const MAX_REQUEST_BYTES: usize = 8 * 1024;
const MAX_WORKERS: usize = 8;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_LONG_POLL_SECS: u64 = 25;

static ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BridgeInfo {
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

#[derive(Deserialize)]
struct ExecuteRequest {
    #[serde(alias = "id")]
    entity_id: String,
    action: ExecuteAction,
}

pub struct WidgetBridge {
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    bridge_path: PathBuf,
    store: Arc<WidgetStore>,
    listener_thread: Option<JoinHandle<()>>,
}

impl WidgetBridge {
    pub fn start(store: Arc<WidgetStore>) -> Result<Self> {
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .context("Bind localhost widget bridge")?;
        let addr = listener.local_addr()?;
        let token = generate_token()?;
        let bridge_path = bridge_file(store.config_path());
        ensure_widgets_dir(store.config_path())?;
        let info = BridgeInfo {
            port: addr.port(),
            token: token.clone(),
            pid: std::process::id(),
        };
        crate::atomic_file::replace(&bridge_path, &serde_json::to_vec(&info)?)?;

        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_store = Arc::clone(&store);
        let token = Arc::new(token);

        let listener_thread = thread::Builder::new()
            .name("widget-bridge".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = stream else {
                        continue;
                    };
                    let Some(permit) = WorkerPermit::try_acquire(&ACTIVE_WORKERS, MAX_WORKERS)
                    else {
                        let _ = write_json_response(
                            stream,
                            503,
                            "Service Unavailable",
                            &serde_json::json!({"error": "bridge busy"}),
                        );
                        continue;
                    };
                    let store = Arc::clone(&thread_store);
                    let token = Arc::clone(&token);
                    let _ = thread::Builder::new()
                        .name("widget-bridge-req".into())
                        .spawn(move || {
                            let _permit = permit;
                            handle_connection(stream, &store, &token);
                        });
                }
            })
            .context("Spawn widget bridge thread")?;

        Ok(Self {
            stop,
            addr,
            bridge_path,
            store,
            listener_thread: Some(listener_thread),
        })
    }

    #[cfg(test)]
    pub fn port(&self) -> u16 {
        self.addr.port()
    }
}

impl Drop for WidgetBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.store.shutdown();
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }
        // Only remove bridge.json if it still belongs to this process.
        if let Ok(bytes) = fs::read(&self.bridge_path)
            && let Ok(info) = serde_json::from_slice::<BridgeInfo>(&bytes)
            && info.pid == std::process::id()
        {
            let _ = fs::remove_file(&self.bridge_path);
        }
    }
}

fn generate_token() -> Result<String> {
    let mut raw = [0u8; 32];
    fill_random(&mut raw)?;
    let mut out = String::with_capacity(64);
    for byte in raw {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Ok(out)
}

#[cfg(unix)]
fn fill_random(buf: &mut [u8]) -> Result<()> {
    fs::File::open("/dev/urandom")
        .context("Open /dev/urandom")?
        .read_exact(buf)
        .context("Read random bytes")
}

#[cfg(windows)]
fn fill_random(buf: &mut [u8]) -> Result<()> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn SystemFunction036(buffer: *mut u8, len: u32) -> u8;
    }
    let len = u32::try_from(buf.len()).context("Random buffer too large")?;
    // SAFETY: `buf` is valid writable memory of length `len`; RtlGenRandom (`SystemFunction036`) fills it.
    let ok = unsafe { SystemFunction036(buf.as_mut_ptr(), len) };
    if ok == 0 {
        bail!("SystemFunction036 failed");
    }
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn handle_connection(stream: TcpStream, store: &WidgetStore, expected_token: &str) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let Ok(write_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream.take(MAX_REQUEST_BYTES as u64));

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return;
    };
    let Some(target) = parts.next() else {
        return;
    };

    let mut auth_header: Option<String> = None;
    let mut has_origin = false;
    let mut content_length = 0usize;

    for _ in 0..64 {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) if line == "\r\n" || line == "\n" => break,
            Ok(_) => {
                if let Some((name, value)) = line.split_once(':') {
                    let name = name.trim();
                    let value = value.trim();
                    if name.eq_ignore_ascii_case("authorization") {
                        auth_header = Some(value.to_owned());
                    } else if name.eq_ignore_ascii_case("origin") {
                        has_origin = true;
                    } else if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.parse().unwrap_or(usize::MAX);
                    }
                }
            }
            Err(_) => return,
        }
    }

    if has_origin {
        let _ = write_json_response(
            write_stream,
            403,
            "Forbidden",
            &serde_json::json!({"error": "origin header rejected"}),
        );
        return;
    }

    let authorized = auth_header
        .as_deref()
        .and_then(|h| h.strip_prefix("Bearer "))
        .is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected_token.as_bytes()));
    if !authorized {
        let _ = write_json_response(
            write_stream,
            401,
            "Unauthorized",
            &serde_json::json!({"error": "unauthorized"}),
        );
        return;
    }

    if content_length > MAX_REQUEST_BYTES {
        let _ = write_json_response(
            write_stream,
            413,
            "Payload Too Large",
            &serde_json::json!({"error": "payload too large"}),
        );
        return;
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        let _ = write_json_response(
            write_stream,
            400,
            "Bad Request",
            &serde_json::json!({"error": "incomplete body"}),
        );
        return;
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    match (method, path) {
        ("GET", "/v1/health") => {
            let _ = write_json_response(
                write_stream,
                200,
                "OK",
                &serde_json::json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}),
            );
        }
        ("GET", "/v1/entities") => {
            let kind = query_param(query, "kind").and_then(|v| WidgetKind::from_query(&v));
            let snapshot = store.list_entities(kind);
            let _ = write_json_response(write_stream, 200, "OK", &snapshot);
        }
        ("GET", "/v1/entity") => {
            if let Some(entity_id) = query_param(query, "id") {
                match store.entity_state(&entity_id) {
                    Ok(state) => {
                        let _ = write_json_response(write_stream, 200, "OK", &state);
                    }
                    Err(error) => {
                        let _ = write_json_response(
                            write_stream,
                            400,
                            "Bad Request",
                            &serde_json::json!({"error": error.to_string()}),
                        );
                    }
                }
            } else {
                let _ = write_json_response(
                    write_stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({"error": "missing entity id"}),
                );
            }
        }
        ("GET", "/v1/state") => {
            let (since, wait_secs) = parse_state_query(query);
            let snapshot = if let Some(since) = since {
                let wait = Duration::from_secs(wait_secs.min(MAX_LONG_POLL_SECS));
                store.wait_snapshot_since(since, wait)
            } else {
                store.snapshot()
            };
            let _ = write_json_response(write_stream, 200, "OK", &snapshot);
        }
        ("POST", "/v1/execute") => match serde_json::from_slice::<ExecuteRequest>(&body) {
            Ok(req) => match store.execute(&req.entity_id, req.action) {
                Ok(state) => {
                    let _ = write_json_response(write_stream, 200, "OK", &state);
                }
                Err(error) => {
                    log(
                        store.config_path(),
                        &format!("Widget execute '{}' failed: {error:#}", req.entity_id),
                    );
                    let _ = write_json_response(
                        write_stream,
                        400,
                        "Bad Request",
                        &serde_json::json!({"error": error.to_string()}),
                    );
                }
            },
            Err(_) => {
                let _ = write_json_response(
                    write_stream,
                    400,
                    "Bad Request",
                    &serde_json::json!({"error": "invalid json request"}),
                );
            }
        },
        ("POST", "/v1/refresh") => match store.refresh_all() {
            Ok(snapshot) => {
                let _ = write_json_response(write_stream, 200, "OK", &snapshot);
            }
            Err(error) => {
                let _ = write_json_response(
                    write_stream,
                    503,
                    "Service Unavailable",
                    &serde_json::json!({"error": error.to_string()}),
                );
            }
        },
        _ => {
            let _ = write_json_response(
                write_stream,
                404,
                "Not Found",
                &serde_json::json!({"error": "not found"}),
            );
        }
    }
}

fn query_param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == name
        {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_state_query(query: &str) -> (Option<u64>, u64) {
    let mut since = None;
    let mut wait = 20u64;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "since" => since = v.parse::<u64>().ok(),
                "wait" => {
                    if let Ok(parsed) = v.parse::<u64>() {
                        wait = parsed;
                    }
                }
                _ => {}
            }
        }
    }
    (since, wait)
}

fn write_json_response<T: Serialize>(
    mut stream: TcpStream,
    status: u16,
    reason: &str,
    payload: &T,
) -> Result<()> {
    let body = serde_json::to_vec(payload)?;
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()?;
    Ok(())
}

/// Minimal HTTP/1.1 client for talking to a local `WidgetBridge` (used by `hexa-agent widget` CLI).
pub fn client_request(
    info: &BridgeInfo,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>)> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), info.port);
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .context("Connect to HexaAgent widget bridge")?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;

    let payload = body.unwrap_or(&[]);
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n",
        info.port, info.token
    );
    if body.is_some() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    stream.flush()?;

    let mut raw = Vec::new();
    stream.take(512 * 1024).read_to_end(&mut raw)?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("Malformed HTTP response from widget bridge"))?;
    let head = std::str::from_utf8(&raw[..split]).context("Invalid UTF-8 HTTP status line")?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| anyhow!("Missing HTTP status from widget bridge"))?;
    Ok((status, raw[split + 4..].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{home_assistant::Settings as HaSettings, widgets::WidgetSnapshot};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_config_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hexa-agent-bridge-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    #[test]
    fn bridge_enforces_auth_origin_and_serves_state() -> Result<()> {
        let path = temp_config_path("auth");
        let dir = path.parent().unwrap().to_owned();
        let res = (|| -> Result<()> {
            let store = WidgetStore::new(path.clone(), HaSettings::default(), true, None);
            store.watch_entity("sensor.temp")?;
            let bridge = WidgetBridge::start(Arc::clone(&store))?;

            let info: BridgeInfo = serde_json::from_slice(&fs::read(bridge_file(&path))?)?;
            assert_eq!(info.port, bridge.port());
            assert_eq!(info.token.len(), 64);

            // Valid request returns snapshot
            let (status, body) =
                client_request(&info, "GET", "/v1/state", None, Duration::from_secs(3))?;
            assert_eq!(status, 200);
            let snap: WidgetSnapshot = serde_json::from_slice(&body)?;
            assert_eq!(snap.items.len(), 1);
            assert_eq!(snap.items[0].id, "sensor.temp");

            // GET /v1/entity?id=... auto-watches and returns state
            let (status, body) = client_request(
                &info,
                "GET",
                "/v1/entity?id=switch.desk_lamp",
                None,
                Duration::from_secs(3),
            )?;
            assert_eq!(status, 200);
            let state: crate::widgets::WidgetState = serde_json::from_slice(&body)?;
            assert_eq!(state.entity_id, "switch.desk_lamp");
            assert!(
                store
                    .watched_entity_ids()
                    .contains(&"switch.desk_lamp".to_owned())
            );

            // Bad token -> 401
            let bad_info = BridgeInfo {
                token: "0".repeat(64),
                ..info.clone()
            };
            let (status, _) =
                client_request(&bad_info, "GET", "/v1/state", None, Duration::from_secs(3))?;
            assert_eq!(status, 401);

            // Origin header -> 403
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, info.port))?;
            write!(
                stream,
                "GET /v1/state HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
                info.token
            )?;
            let mut resp = String::new();
            stream.read_to_string(&mut resp)?;
            assert!(resp.starts_with("HTTP/1.1 403"));

            // Invalid entity id -> 400
            let (status, _) = client_request(
                &info,
                "POST",
                "/v1/execute",
                Some(br#"{"entity_id":"person.not_allowed","action":"trigger"}"#),
                Duration::from_secs(3),
            )?;
            assert_eq!(status, 400);

            drop(bridge);
            assert!(!bridge_file(&path).exists());
            Ok(())
        })();
        let _ = fs::remove_dir_all(&dir);
        res
    }
}
