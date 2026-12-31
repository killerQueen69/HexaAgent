//! Reconcile Home Assistant's native `mpd` integration entry and link it with the MQTT device.
use super::{
    MAX_REGISTRY_WS_MESSAGE, Settings, api_url, checked_entry_id, config_entry_exists,
    connect_ws_with_limit, delete_config_entry, get_json, http_status_error, list_config_entries,
    post_json_with, read_registration_file, validate, ws_send,
};
use crate::{atomic_file, logging};
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    path::Path,
    sync::{Mutex, atomic::AtomicBool},
    thread,
    time::Duration,
};
use tungstenite::Message as WsMessage;

const REGISTRATION_FILE: &str = "home-assistant-mpd.json";
static SYNC_LOCK: Mutex<()> = Mutex::new(());

#[derive(Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
struct Registration {
    server: String,
    host: String,
    port: u16,
    owned_entry: Option<String>,
    device_id: Option<String>,
    password_hash: Option<String>,
}

fn password_fingerprint(password: &str) -> String {
    let hash = password
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |acc, &b| {
            acc.wrapping_mul(0x0000_0100_0000_01b3) ^ u64::from(b)
        });
    format!("{hash:016x}")
}

pub(crate) fn saved_device_url(path: &Path, settings: &Settings) -> Option<String> {
    if !settings.configured() {
        return None;
    }
    let reg = read_registration(&path.with_file_name(REGISTRATION_FILE)).ok()??;
    let server = api_url(settings, "").ok()?;
    if reg.server != server {
        return None;
    }
    device_url(reg.device_id.as_deref()?)
}

pub(crate) fn cleanup(path: &Path, settings: &Settings) -> Result<()> {
    let _lock = SYNC_LOCK
        .lock()
        .map_err(|_| anyhow!("Home Assistant media player sync is unavailable"))?;
    let file = path.with_file_name(REGISTRATION_FILE);
    let Some(previous) = read_registration(&file)? else {
        return Ok(());
    };
    if !settings.configured() {
        return Ok(());
    }
    let server = api_url(settings, "")?;
    if previous.server == server {
        let entry_id = previous.owned_entry.clone().or_else(|| {
            find_matching_mpd_entry(
                settings,
                &previous.host,
                previous.port,
                "",
                previous.device_id.as_deref(),
                false,
            )
        });
        if let Some(entry_id) = entry_id.as_deref() {
            remove(settings, entry_id)?;
        }
        let _ = fs::remove_file(&file);
    }
    Ok(())
}

pub(crate) fn sync(
    path: &Path,
    settings: &Settings,
    node: &str,
    enabled: bool,
    port: u16,
    password: &str,
    advertised_ip: Option<IpAddr>,
) -> Result<Option<String>> {
    let _lock = SYNC_LOCK
        .lock()
        .map_err(|_| anyhow!("Home Assistant media player sync is unavailable"))?;
    let file = path.with_file_name(REGISTRATION_FILE);
    let previous = read_registration(&file)?;

    if !settings.configured() {
        return Ok(None);
    }
    let server = api_url(settings, "")?;

    if !enabled {
        if let Some(prev) = previous {
            if prev.server == server
                && let Some(entry_id) = prev.owned_entry.as_deref()
            {
                remove(settings, entry_id)?;
            }
            let _ = fs::remove_file(&file);
        }
        return Ok(None);
    }

    let host = match advertised_ip {
        Some(ip) => ip,
        None => local_ip_for(settings)?,
    }
    .to_string();
    let pw_hash = password_fingerprint(password);
    if let Some(prev) = &previous
        && prev.server == server
        && prev.host == host
        && prev.port == port
        && prev.password_hash.as_deref() == Some(pw_hash.as_str())
    {
        let keep = match prev.owned_entry.as_deref() {
            None => !list_mpd_entries(settings)?.is_empty(),
            Some(entry_id) => exists(settings, entry_id)?,
        };
        if keep {
            if let Some(id) = prev.device_id.as_deref() {
                return Ok(device_url(id));
            }
            let candidates = match prev.owned_entry.as_deref() {
                Some(entry_id) => vec![entry_id.to_owned()],
                None => list_mpd_entries(settings).unwrap_or_default(),
            };
            if !candidates.is_empty() {
                match link_mpd_device(settings, node, &candidates) {
                    Ok(Some(dev_id)) => {
                        let updated = Registration {
                            device_id: Some(dev_id.clone()),
                            server: prev.server.clone(),
                            host: prev.host.clone(),
                            port: prev.port,
                            owned_entry: prev.owned_entry.clone(),
                            password_hash: prev.password_hash.clone(),
                        };
                        let _ = atomic_file::replace(&file, &serde_json::to_vec(&updated)?);
                        return Ok(device_url(&dev_id));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        logging::log(path, &format!("Home Assistant MPD device link: {error:#}"));
                    }
                }
            }
            return Ok(None);
        }
    }

    let same_endpoint = previous
        .as_ref()
        .is_some_and(|prev| prev.server == server && prev.host == host && prev.port == port);
    if same_endpoint
        && let Some(entry_id) = previous.as_ref().and_then(|p| p.owned_entry.as_deref())
    {
        let _ = remove(settings, entry_id);
    }

    let mut owned_entry = enable(settings, &host, port, password)?;
    if owned_entry.is_none()
        && let Some(stale_id) = find_matching_mpd_entry(
            settings,
            &host,
            port,
            node,
            previous.as_ref().and_then(|p| p.device_id.as_deref()),
            true,
        )
        && remove(settings, &stale_id).is_ok()
    {
        owned_entry = enable(settings, &host, port, password)?;
    }
    if !same_endpoint
        && let Some(prev) = &previous
        && prev.server == server
        && let Some(old_entry) = prev.owned_entry.as_deref()
        && owned_entry.as_deref() != Some(old_entry)
    {
        let _ = remove(settings, old_entry);
    }
    let candidates = match owned_entry.as_deref() {
        Some(entry_id) => vec![entry_id.to_owned()],
        None => list_mpd_entries(settings).unwrap_or_default(),
    };
    let device_id = if candidates.is_empty() {
        None
    } else {
        match link_mpd_device(settings, node, &candidates) {
            Ok(dev_id) => dev_id,
            Err(error) => {
                logging::log(path, &format!("Home Assistant MPD device link: {error:#}"));
                None
            }
        }
    };
    let registration = Registration {
        server,
        host,
        port,
        owned_entry,
        device_id: device_id.clone(),
        password_hash: Some(pw_hash),
    };
    atomic_file::replace(&file, &serde_json::to_vec(&registration)?)?;
    Ok(device_id.as_deref().and_then(device_url))
}

fn display_name(node: &str) -> &str {
    match node {
        "pc" => "PC",
        "mac" => "Mac",
        "linux" => "Linux",
        _ => node,
    }
}

fn desired_device_name(node: &str) -> String {
    format!("HexaAgent {} Media player", display_name(node))
}

fn title_matches_host(title: &str, host: &str, port: u16) -> bool {
    if host.is_empty() {
        return false;
    }
    let host_port = format!("{host}:{port}");
    if title == host || title == host_port {
        return true;
    }
    let mut start = 0;
    while let Some(rel) = title[start..].find(host) {
        let idx = start + rel;
        let end = idx + host.len();
        let left_ok = idx == 0
            || !title[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-'));
        let right_ok = end == title.len()
            || !title[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
        if left_ok && right_ok {
            return true;
        }
        start = end;
    }
    false
}

fn list_mpd_entry_summaries(settings: &Settings) -> Result<Vec<(String, String)>> {
    let entries = get_json(settings, "config/config_entries/entry")?;
    let entries = entries
        .as_array()
        .context("Invalid Home Assistant config entries response")?;
    Ok(entries
        .iter()
        .filter(|entry| entry["domain"] == "mpd")
        .filter_map(|entry| {
            let id = entry["entry_id"].as_str()?;
            let title = entry["title"].as_str().unwrap_or("");
            Some((id.to_owned(), title.to_owned()))
        })
        .collect())
}

fn find_matching_mpd_entry(
    settings: &Settings,
    host: &str,
    port: u16,
    node: &str,
    saved_device_id: Option<&str>,
    allow_single_fallback: bool,
) -> Option<String> {
    let entries = list_mpd_entry_summaries(settings).ok()?;
    if entries.is_empty() {
        return None;
    }
    if let Some((entry_id, _)) = entries
        .iter()
        .find(|(_, title)| title_matches_host(title, host, port))
    {
        return Some(entry_id.clone());
    }
    if entries.len() == 1 && allow_single_fallback {
        return Some(entries[0].0.clone());
    }
    if node.is_empty() && saved_device_id.is_none() {
        return None;
    }

    let stop = AtomicBool::new(false);
    let mut socket = connect_ws_with_limit(settings, &stop, MAX_REGISTRY_WS_MESSAGE).ok()?;
    let read_json = |socket: &mut super::Socket| -> Result<Value> {
        loop {
            match socket.read()? {
                WsMessage::Text(text) => return Ok(serde_json::from_str(&text)?),
                WsMessage::Ping(data) => socket.send(WsMessage::Pong(data))?,
                WsMessage::Pong(_) => {}
                WsMessage::Close(_) => anyhow::bail!("Home Assistant WebSocket closed"),
                _ => {}
            }
        }
    };
    if read_json(&mut socket).ok()?["type"] != "auth_required" {
        return None;
    }
    ws_send(
        &mut socket,
        json!({"type": "auth", "access_token": settings.token}),
    )
    .ok()?;
    if read_json(&mut socket).ok()?["type"] != "auth_ok" {
        return None;
    }
    let mut next_id = 1u64;
    let mut rpc = |socket: &mut super::Socket, mut req: Value| -> Result<Value> {
        let id = next_id;
        next_id += 1;
        req["id"] = json!(id);
        ws_send(socket, req)?;
        loop {
            let msg = read_json(socket)?;
            if msg["type"] == "result" && msg["id"] == id {
                return Ok(msg);
            }
        }
    };

    let candidate_ids: Vec<&str> = entries.iter().map(|(id, _)| id.as_str()).collect();
    let desired_name = (!node.is_empty()).then(|| desired_device_name(node));
    let desired_entity = (!node.is_empty()).then(|| format!("media_player.{node}_media_player"));

    if let Ok(devices) = rpc(&mut socket, json!({"type": "config/device_registry/list"}))
        && let Some(list) = devices["result"].as_array()
    {
        for dev in list {
            let Some(dev_entries) = dev["config_entries"].as_array() else {
                continue;
            };
            let Some(entry_id) = dev_entries
                .iter()
                .filter_map(Value::as_str)
                .find(|entry| candidate_ids.contains(entry))
            else {
                continue;
            };
            let matches_saved = saved_device_id.is_some_and(|id| dev["id"].as_str() == Some(id));
            let matches_name = desired_name
                .as_deref()
                .is_some_and(|name| dev["name_by_user"].as_str() == Some(name));
            if matches_saved || matches_name {
                return Some(entry_id.to_owned());
            }
        }
    }

    if let Some(desired_entity) = desired_entity
        && let Ok(entities) = rpc(&mut socket, json!({"type": "config/entity_registry/list"}))
        && let Some(list) = entities["result"].as_array()
    {
        for ent in list {
            if ent["platform"].as_str() == Some("mpd")
                && ent["entity_id"].as_str() == Some(desired_entity.as_str())
                && let Some(entry_id) = ent["config_entry_id"].as_str()
                && candidate_ids.contains(&entry_id)
            {
                return Some(entry_id.to_owned());
            }
        }
    }
    None
}

fn device_url(device_id: &str) -> Option<String> {
    if device_id.is_empty()
        || !device_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(format!("homeassistant://config/devices/device/{device_id}"))
}

/// Renames the MPD device/entity to match HexaAgent's node, syncs its area with the MQTT device,
/// and returns the MPD device registry ID so the MQTT device page can link straight to it.
fn link_mpd_device(
    settings: &Settings,
    node: &str,
    candidate_entries: &[String],
) -> Result<Option<String>> {
    let stop = AtomicBool::new(false);
    let mut socket = connect_ws_with_limit(settings, &stop, MAX_REGISTRY_WS_MESSAGE)?;

    let read_json = |socket: &mut super::Socket| -> Result<Value> {
        loop {
            match socket.read()? {
                WsMessage::Text(text) => return Ok(serde_json::from_str(&text)?),
                WsMessage::Ping(data) => socket.send(WsMessage::Pong(data))?,
                WsMessage::Pong(_) => {}
                WsMessage::Close(_) => anyhow::bail!("Home Assistant WebSocket closed"),
                _ => {}
            }
        }
    };

    if read_json(&mut socket)?["type"] != "auth_required" {
        return Ok(None);
    }
    ws_send(
        &mut socket,
        json!({"type": "auth", "access_token": settings.token}),
    )?;
    if read_json(&mut socket)?["type"] != "auth_ok" {
        return Ok(None);
    }

    let mut next_id = 1u64;
    let mut rpc = |socket: &mut super::Socket, mut req: Value| -> Result<Value> {
        let id = next_id;
        next_id += 1;
        req["id"] = json!(id);
        ws_send(socket, req)?;
        loop {
            let msg = read_json(socket)?;
            if msg["type"] == "result" && msg["id"] == id {
                return Ok(msg);
            }
        }
    };

    let desired_name = desired_device_name(node);
    let desired_entity = format!("media_player.{node}_media_player");
    let mqtt_ident = format!("hexa_agent_{node}");

    let mut mpd_device_id = None;
    let mut matched_entry_id = (candidate_entries.len() == 1).then(|| candidate_entries[0].clone());
    let mut mqtt_area_id = None;

    for delay_ms in [0u64, 250, 500, 1000] {
        if delay_ms > 0 {
            thread::sleep(Duration::from_millis(delay_ms));
        }
        let devices = rpc(&mut socket, json!({"type": "config/device_registry/list"}))?;
        let Some(list) = devices["result"].as_array() else {
            break;
        };
        for dev in list {
            if mqtt_area_id.is_none()
                && dev["identifiers"].as_array().is_some_and(|idents| {
                    idents.iter().any(|pair| {
                        pair.as_array().is_some_and(|arr| {
                            arr.len() == 2
                                && arr[0].as_str() == Some("mqtt")
                                && arr[1].as_str() == Some(mqtt_ident.as_str())
                        })
                    })
                })
            {
                mqtt_area_id = dev["area_id"].as_str().map(str::to_owned);
            }
            if mpd_device_id.is_none()
                && let Some(entries) = dev["config_entries"].as_array()
                && let Some(entry_id) = entries
                    .iter()
                    .filter_map(Value::as_str)
                    .find(|entry| candidate_entries.iter().any(|candidate| candidate == entry))
            {
                let matches = candidate_entries.len() == 1
                    || dev["name_by_user"].as_str() == Some(desired_name.as_str());
                if matches {
                    mpd_device_id = dev["id"].as_str().map(str::to_owned);
                    matched_entry_id = Some(entry_id.to_owned());
                }
            }
        }
        if mpd_device_id.is_some() || candidate_entries.len() > 1 {
            break;
        }
    }

    let entities = rpc(&mut socket, json!({"type": "config/entity_registry/list"}))?;
    if let Some(list) = entities["result"].as_array() {
        for ent in list {
            if ent["platform"].as_str() != Some("mpd") {
                continue;
            }
            let Some(ent_entry) = ent["config_entry_id"].as_str() else {
                continue;
            };
            if !candidate_entries.iter().any(|c| c == ent_entry) {
                continue;
            }
            let Some(current_id) = ent["entity_id"].as_str() else {
                continue;
            };
            let matches_entry = matched_entry_id.as_deref() == Some(ent_entry);
            let matches_entity = current_id == desired_entity;
            if !matches_entry && !matches_entity {
                continue;
            }
            if mpd_device_id.is_none() {
                mpd_device_id = ent["device_id"].as_str().map(str::to_owned);
            }
            if current_id != desired_entity {
                let _ = rpc(
                    &mut socket,
                    json!({
                        "type": "config/entity_registry/update",
                        "entity_id": current_id,
                        "new_entity_id": desired_entity,
                        "name": desired_name,
                    }),
                );
            }
            break;
        }
    }

    if let Some(dev_id) = &mpd_device_id {
        let mut update = json!({
            "type": "config/device_registry/update",
            "device_id": dev_id,
            "name_by_user": desired_name,
        });
        if let Some(area) = &mqtt_area_id {
            update["area_id"] = json!(area);
        }
        let _ = rpc(&mut socket, update);
    }

    Ok(mpd_device_id)
}

fn read_registration(file: &Path) -> Result<Option<Registration>> {
    read_registration_file(file)
}

fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (a == 100 && (64..=127).contains(&b))
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_local_ip(IpAddr::V4(mapped));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback() || (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

pub(crate) fn local_ip_for(settings: &Settings) -> Result<IpAddr> {
    let url = validate(settings)?;
    let mut addrs: Vec<SocketAddr> = url
        .socket_addrs(|| None)
        .context("Could not resolve Home Assistant host address")?;
    ensure!(
        !addrs.is_empty(),
        "Home Assistant host resolved to no addresses"
    );
    addrs.sort_by_key(|addr| (!is_local_ip(addr.ip()), addr.is_ipv6()));
    let mut last_err = None;
    for remote in addrs {
        let bind: SocketAddr = match remote {
            SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
            SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
        };
        let attempt = (|| -> Result<IpAddr> {
            let socket = UdpSocket::bind(bind)?;
            // UDP connect selects the outbound interface without transmitting packets.
            socket.connect(remote)?;
            let ip = socket.local_addr()?.ip();
            ensure!(
                !ip.is_unspecified(),
                "Outbound interface address is unspecified"
            );
            Ok(ip)
        })();
        match attempt {
            Ok(ip) => return Ok(ip),
            Err(error) => last_err = Some(error),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("Could not determine local IP for Home Assistant")))
}

fn enable(settings: &Settings, host: &str, port: u16, password: &str) -> Result<Option<String>> {
    let flow = post_json_with(
        settings,
        "config/config_entries/flow",
        json!({ "handler": "mpd" }),
        http_status_error,
    )?;
    ensure!(
        flow["type"] == "form" && flow["step_id"] == "user",
        "Unexpected Home Assistant MPD setup response"
    );
    let flow_id = checked_entry_id(&flow["flow_id"], "flow")?;
    let mut payload =
        serde_json::Map::from_iter([("host".into(), json!(host)), ("port".into(), json!(port))]);
    if !password.is_empty() {
        payload.insert("password".into(), json!(password));
    }
    let result = post_json_with(
        settings,
        &format!("config/config_entries/flow/{flow_id}"),
        Value::Object(payload),
        http_status_error,
    )?;
    match result["type"].as_str() {
        Some("create_entry") => Ok(Some(
            checked_entry_id(&result["result"]["entry_id"], "entry")?.to_owned(),
        )),
        Some("abort") if result["reason"] == "already_configured" => Ok(None),
        _ => Err(anyhow!(
            "Home Assistant could not connect to HexaAgent MPD at {host}:{port}; check local firewall rules"
        )),
    }
}

fn list_mpd_entries(settings: &Settings) -> Result<Vec<String>> {
    list_config_entries(settings, "mpd")
}

fn exists(settings: &Settings, entry_id: &str) -> Result<bool> {
    config_entry_exists(settings, "mpd", entry_id)
}

fn remove(settings: &Settings, entry_id: &str) -> Result<()> {
    delete_config_entry(settings, "mpd", entry_id, http_status_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        thread,
    };

    #[test]
    fn registers_reuses_and_removes_native_ha_mpd_entry() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        let server = thread::spawn(move || -> Result<()> {
            let steps = [
                (
                    "POST /api/config/config_entries/flow ",
                    r#"{"type":"form","step_id":"user","flow_id":"flow_1"}"#,
                ),
                (
                    "POST /api/config/config_entries/flow/flow_1 ",
                    r#"{"type":"create_entry","result":{"entry_id":"mpd_entry_1"}}"#,
                ),
                ("GET /api/websocket ", ""),
                (
                    "GET /api/config/config_entries/entry ",
                    r#"[{"domain":"mpd","entry_id":"mpd_entry_1"}]"#,
                ),
                ("GET /api/websocket ", ""),
                (
                    "GET /api/config/config_entries/entry ",
                    r#"[{"domain":"mpd","entry_id":"mpd_entry_1"}]"#,
                ),
                (
                    "DELETE /api/config/config_entries/entry/mpd_entry_1 ",
                    r#"{"require_restart":false}"#,
                ),
            ];
            for (expected, body) in steps {
                let (mut stream, _) = listener.accept()?;
                let mut reader = BufReader::new(stream.try_clone()?);
                let mut line = String::new();
                reader.read_line(&mut line)?;
                assert!(line.starts_with(expected), "got {line:?}, want {expected}");
                let mut content_len = 0usize;
                loop {
                    line.clear();
                    if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(val) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse()?;
                    }
                }
                if content_len > 0 {
                    let mut req_body = vec![0; content_len];
                    reader.read_exact(&mut req_body)?;
                }
                if expected.starts_with("GET /api/websocket") {
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )?;
                } else {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )?;
                }
            }
            Ok(())
        });

        let dir = std::env::temp_dir().join(format!(
            "hexa-mpd-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");
        let settings = Settings {
            url: format!("http://{addr}"),
            token: "test-token".into(),
            ..Settings::default()
        };
        let result = (|| -> Result<()> {
            sync(&path, &settings, "mac", true, 6600, "secret", None)?;
            assert!(dir.join(REGISTRATION_FILE).exists());
            // Idempotent re-sync checks entry existence.
            sync(&path, &settings, "mac", true, 6600, "secret", None)?;
            // Disabling deletes the owned entry and registration file.
            sync(&path, &settings, "mac", false, 6600, "secret", None)?;
            assert!(!dir.join(REGISTRATION_FILE).exists());
            Ok(())
        })();
        let _ = fs::remove_dir_all(&dir);
        result?;
        server.join().expect("mock HA server thread")?;
        Ok(())
    }

    #[test]
    fn matches_mpd_titles_without_prefix_collisions() {
        assert!(title_matches_host("192.168.0.247", "192.168.0.247", 6600));
        assert!(title_matches_host(
            "192.168.0.247:6600",
            "192.168.0.247",
            6600
        ));
        assert!(title_matches_host(
            "MPD (192.168.0.247:6600)",
            "192.168.0.247",
            6600
        ));
        assert!(!title_matches_host("192.168.0.247", "192.168.0.24", 6600));
        assert!(!title_matches_host("192.168.0.100", "192.168.0.247", 6600));
    }

    #[test]
    fn replaces_stale_already_configured_entry_and_links_large_registry_payload() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        let server = thread::spawn(move || -> Result<()> {
            let accept_http = |listener: &TcpListener, expected: &str, body: &str| -> Result<()> {
                let (mut stream, _) = listener.accept()?;
                let mut reader = BufReader::new(stream.try_clone()?);
                let mut line = String::new();
                reader.read_line(&mut line)?;
                assert!(line.starts_with(expected), "got {line:?}, want {expected}");
                let mut content_len = 0usize;
                loop {
                    line.clear();
                    if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(val) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse()?;
                    }
                }
                if content_len > 0 {
                    let mut req_body = vec![0; content_len];
                    reader.read_exact(&mut req_body)?;
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )?;
                Ok(())
            };

            accept_http(
                &listener,
                "POST /api/config/config_entries/flow ",
                r#"{"type":"form","step_id":"user","flow_id":"flow_existing"}"#,
            )?;
            accept_http(
                &listener,
                "POST /api/config/config_entries/flow/flow_existing ",
                r#"{"type":"abort","reason":"already_configured"}"#,
            )?;
            accept_http(
                &listener,
                "GET /api/config/config_entries/entry ",
                r#"[{"domain":"mpd","entry_id":"existing_mpd_1","title":"127.0.0.1"},{"domain":"mpd","entry_id":"other_pc_mpd","title":"192.168.0.50"}]"#,
            )?;
            accept_http(
                &listener,
                "GET /api/config/config_entries/entry ",
                r#"[{"domain":"mpd","entry_id":"existing_mpd_1","title":"127.0.0.1"},{"domain":"mpd","entry_id":"other_pc_mpd","title":"192.168.0.50"}]"#,
            )?;
            accept_http(
                &listener,
                "DELETE /api/config/config_entries/entry/existing_mpd_1 ",
                r#"{"require_restart":false}"#,
            )?;
            accept_http(
                &listener,
                "POST /api/config/config_entries/flow ",
                r#"{"type":"form","step_id":"user","flow_id":"flow_recreated"}"#,
            )?;
            accept_http(
                &listener,
                "POST /api/config/config_entries/flow/flow_recreated ",
                r#"{"type":"create_entry","result":{"entry_id":"mpd_entry_2"}}"#,
            )?;

            let (stream, _) = listener.accept()?;
            let mut ws = tungstenite::accept(stream)?;
            ws.send(WsMessage::Text(r#"{"type":"auth_required"}"#.into()))?;
            let auth: Value = serde_json::from_str(ws.read()?.to_text()?)?;
            assert_eq!(auth["type"], "auth");
            ws.send(WsMessage::Text(r#"{"type":"auth_ok"}"#.into()))?;

            // Return > 256 KiB device registry payload to verify the raised WS limit.
            let padding = "x".repeat(300 * 1024);
            let mut updated_entity = false;
            let mut updated_device = false;
            for _ in 0..4 {
                let req: Value = serde_json::from_str(ws.read()?.to_text()?)?;
                let id = req["id"].as_u64().unwrap();
                let resp = match req["type"].as_str() {
                    Some("config/device_registry/list") => json!({
                        "id": id,
                        "type": "result",
                        "success": true,
                        "result": [
                            {"id": "pad", "name": padding, "config_entries": [], "identifiers": []},
                            {
                                "id": "mqtt_dev_1",
                                "area_id": "office",
                                "config_entries": ["mqtt_entry"],
                                "identifiers": [["mqtt", "hexa_agent_mac"]]
                            },
                            {
                                "id": "mpd_dev_99",
                                "config_entries": ["mpd_entry_2"],
                                "identifiers": [["mpd", "mpd_entry_2"]]
                            }
                        ]
                    }),
                    Some("config/entity_registry/list") => json!({
                        "id": id,
                        "type": "result",
                        "success": true,
                        "result": [{
                            "entity_id": "media_player.music_player_daemon",
                            "platform": "mpd",
                            "config_entry_id": "mpd_entry_2",
                            "device_id": "mpd_dev_99"
                        }]
                    }),
                    Some("config/entity_registry/update") => {
                        assert_eq!(req["entity_id"], "media_player.music_player_daemon");
                        assert_eq!(req["new_entity_id"], "media_player.mac_media_player");
                        updated_entity = true;
                        json!({"id": id, "type": "result", "success": true, "result": {}})
                    }
                    Some("config/device_registry/update") => {
                        assert_eq!(req["device_id"], "mpd_dev_99");
                        assert_eq!(req["name_by_user"], "HexaAgent Mac Media player");
                        assert_eq!(req["area_id"], "office");
                        updated_device = true;
                        json!({"id": id, "type": "result", "success": true, "result": {}})
                    }
                    other => panic!("unexpected WS rpc: {other:?}"),
                };
                ws.send(WsMessage::Text(resp.to_string().into()))?;
            }
            assert!(updated_entity && updated_device);
            Ok(())
        });

        let dir = std::env::temp_dir().join(format!(
            "hexa-mpd-ws-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");
        let settings = Settings {
            url: format!("http://{addr}"),
            token: "test-token".into(),
            ..Settings::default()
        };
        let result = (|| -> Result<()> {
            let url = sync(&path, &settings, "mac", true, 6600, "secret", None)?;
            assert_eq!(
                url.as_deref(),
                Some("homeassistant://config/devices/device/mpd_dev_99")
            );
            assert_eq!(
                saved_device_url(&path, &settings).as_deref(),
                Some("homeassistant://config/devices/device/mpd_dev_99")
            );
            let reg = read_registration(&dir.join(REGISTRATION_FILE))?.unwrap();
            assert_eq!(reg.owned_entry.as_deref(), Some("mpd_entry_2"));
            assert_eq!(reg.device_id.as_deref(), Some("mpd_dev_99"));
            assert!(reg.password_hash.is_some());
            Ok(())
        })();
        let _ = fs::remove_dir_all(&dir);
        result?;
        server.join().expect("mock HA ws server thread")?;
        Ok(())
    }

    #[test]
    fn preserves_previous_entry_when_new_ip_cannot_connect() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        let server = thread::spawn(move || -> Result<()> {
            let steps = [
                (
                    "POST /api/config/config_entries/flow ",
                    r#"{"type":"form","step_id":"user","flow_id":"flow_remote"}"#,
                ),
                (
                    "POST /api/config/config_entries/flow/flow_remote ",
                    r#"{"type":"form","errors":{"base":"cannot_connect"}}"#,
                ),
            ];
            for (expected, body) in steps {
                let (mut stream, _) = listener.accept()?;
                let mut reader = BufReader::new(stream.try_clone()?);
                let mut line = String::new();
                reader.read_line(&mut line)?;
                assert!(line.starts_with(expected), "got {line:?}, want {expected}");
                let mut content_len = 0usize;
                loop {
                    line.clear();
                    if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(val) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse()?;
                    }
                }
                if content_len > 0 {
                    let mut req_body = vec![0; content_len];
                    reader.read_exact(&mut req_body)?;
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )?;
            }
            Ok(())
        });

        let dir = std::env::temp_dir().join(format!(
            "hexa-mpd-preserve-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");
        let settings = Settings {
            url: format!("http://{addr}"),
            token: "test-token".into(),
            ..Settings::default()
        };
        let initial = Registration {
            server: api_url(&settings, "")?,
            host: "192.168.0.247".into(),
            port: 6600,
            owned_entry: Some("mpd_entry_home".into()),
            device_id: Some("dev_home".into()),
            password_hash: Some(password_fingerprint("secret")),
        };
        atomic_file::replace(&dir.join(REGISTRATION_FILE), &serde_json::to_vec(&initial)?)?;

        let err = sync(
            &path,
            &settings,
            "mac",
            true,
            6600,
            "secret",
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 6))),
        )
        .unwrap_err();
        assert!(err.to_string().contains("192.168.1.6:6600"));
        let saved = read_registration(&dir.join(REGISTRATION_FILE))?.unwrap();
        assert_eq!(saved.owned_entry.as_deref(), Some("mpd_entry_home"));
        assert_eq!(saved.host, "192.168.0.247");
        let _ = fs::remove_dir_all(&dir);
        server.join().expect("mock HA server thread")?;
        Ok(())
    }
}
