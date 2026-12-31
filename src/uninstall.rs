//! Remove Home Assistant entities, automations, scripts, integrations, and MQTT retained state on uninstall.
use crate::{
    home_assistant::{self, Settings as HaSettings},
    mqtt_config::{Config, CustomCommand},
};
use anyhow::{Context, Result, bail};
use rumqttc::{Client, Event, Incoming, MqttOptions, Outgoing, PublishOptions, QoS};
use std::{
    collections::BTreeSet,
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};

pub(crate) const UNINSTALL_CLEANUP_ARG: &str = "--uninstall-cleanup";

const MQTT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MQTT_PURGE_TIMEOUT: Duration = Duration::from_secs(8);
const MQTT_DISCONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const MQTT_MAX_INFLIGHT: usize = 16;

const STATIC_DISCOVERY: &[(&str, &str)] = &[
    ("switch", ""),
    ("switch", "_camera"),
    ("switch", "_power"),
    ("switch", "_speaker_mute"),
    ("number", "_speaker_volume"),
    ("button", "_lock"),
    ("button", "_sleep"),
    ("button", "_display_off"),
    ("button", "_restart"),
    ("button", "_shutdown"),
    ("button", "_wake"),
    ("button", "_media_play_pause"),
    ("button", "_media_previous"),
    ("button", "_media_next"),
    ("binary_sensor", "_microphone_use"),
    ("binary_sensor", "_camera_use"),
    ("binary_sensor", "_ac_power"),
    ("binary_sensor", "_battery_charging"),
    ("binary_sensor", "_lid"),
    ("binary_sensor", "_session_locked"),
    ("sensor", "_media_player"),
    ("sensor", "_cpu_usage"),
    ("sensor", "_cpu_temperature"),
    ("sensor", "_gpu_usage"),
    ("sensor", "_gpu_temperature"),
    ("sensor", "_ram_usage"),
    ("sensor", "_disk_usage"),
    ("sensor", "_battery"),
    ("sensor", "_chip_temperature"),
    ("sensor", "_idle_time"),
    ("sensor", "_last_active"),
    ("sensor", "_active_app"),
    ("sensor", "_active_window"),
    ("sensor", "_network_type"),
    ("sensor", "_wifi_ssid"),
    ("sensor", "_local_ip"),
    ("event", "_session"),
    ("event", "_notification_action"),
    ("notify", ""),
];

const STATIC_STATE_SUFFIXES: &[&str] = &[
    "state",
    "availability",
    "camera/state",
    "wake/config",
    "playback/state",
    "media_player/state",
    "microphone_use/state",
    "camera_use/state",
    "system/state",
    "session/state",
    "active_window/state",
    "network/state",
];

pub(crate) fn run(path: &Path) -> ExitCode {
    let warnings = cleanup(path);
    for warning in &warnings {
        eprintln!("HexaAgent uninstall cleanup: {warning}");
    }
    if warnings.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

pub(crate) fn cleanup(path: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    let cfg = if path.exists() {
        match Config::load(path) {
            Ok(cfg) => Some(cfg),
            Err(error) => {
                warnings.push(format!("could not load config.toml: {error:#}"));
                None
            }
        }
    } else {
        None
    };

    let ha = match HaSettings::load(path) {
        Ok(settings) => settings,
        Err(error) => {
            warnings.push(format!("could not load home-assistant.json: {error:#}"));
            HaSettings::default()
        }
    };

    let mqtt_configured = cfg.as_ref().is_some_and(|c| !c.host.trim().is_empty());
    let ha_configured = ha.configured();
    if !mqtt_configured && !ha_configured {
        return warnings;
    }

    let mut nodes = BTreeSet::new();
    if let Some(cfg) = &cfg
        && !cfg.node.is_empty()
    {
        nodes.insert(cfg.node.clone());
    }
    if let Some(node) = home_assistant::wake_registration::registered_power_node(path) {
        nodes.insert(node);
    }
    if let Some(node) = home_assistant::notify_script::registered_node(path) {
        nodes.insert(node);
    }

    // Collect any extra dynamic MQTT discovery topics (such as previously removed custom commands)
    // from Home Assistant's entity registry before clearing retained broker topics.
    let extra_discovery = if ha_configured && !nodes.is_empty() {
        home_assistant::inspect_mqtt_discovery_topics(&ha, &nodes).unwrap_or_default()
    } else {
        Vec::new()
    };

    if let Some(cfg) = &cfg
        && mqtt_configured
    {
        let topics = mqtt_cleanup_topics(&nodes, &cfg.custom_commands, &extra_discovery);
        if let Err(error) = purge_mqtt(path, cfg, &topics) {
            warnings.push(format!("MQTT cleanup failed: {error:#}"));
        }
    }

    if ha_configured {
        if let Err(error) = home_assistant::wake_registration::cleanup(path, &ha, &nodes) {
            warnings.push(format!(
                "Home Assistant power/wake cleanup failed: {error:#}"
            ));
        }
        if let Err(error) = home_assistant::notify_script::cleanup(path, &ha, &nodes) {
            warnings.push(format!(
                "Home Assistant notification script cleanup failed: {error:#}"
            ));
        }
        if let Err(error) = home_assistant::mpd::cleanup(path, &ha) {
            warnings.push(format!("Home Assistant MPD cleanup failed: {error:#}"));
        }
        if let Err(error) = home_assistant::purge_mqtt_registry(&ha, &nodes) {
            warnings.push(format!("Home Assistant registry cleanup failed: {error:#}"));
        }
    }

    warnings
}

fn mqtt_cleanup_topics(
    nodes: &BTreeSet<String>,
    custom_commands: &[CustomCommand],
    extra_discovery: &[String],
) -> BTreeSet<String> {
    let mut topics = BTreeSet::new();
    for node in nodes {
        for (component, suffix) in STATIC_DISCOVERY {
            topics.insert(format!(
                "homeassistant/{component}/hexa_agent_{node}{suffix}/config"
            ));
        }
        for cmd in custom_commands {
            topics.insert(format!(
                "homeassistant/button/hexa_agent_{node}_cmd_{}/config",
                cmd.id
            ));
        }
        for suffix in STATIC_STATE_SUFFIXES {
            topics.insert(format!("hexa-agent/{node}/{suffix}"));
        }
    }
    for topic in extra_discovery {
        topics.insert(topic.clone());
    }
    topics
}

fn purge_mqtt(path: &Path, cfg: &Config, topics: &BTreeSet<String>) -> Result<()> {
    if topics.is_empty() {
        return Ok(());
    }
    // No Last Will: closing the cleanup session must not re-retain availability = "offline".
    let mut options = MqttOptions::new(
        format!("hexa-agent-cleanup-{}", cfg.node),
        (cfg.host.as_str(), cfg.port.max(1)),
    );
    if !cfg.username.is_empty() {
        options.set_credentials(cfg.username.clone(), cfg.password.clone());
    }
    options.set_keep_alive(10).set_clean_session(true);
    options.set_transport(cfg.transport(path)?);

    let (client, mut connection) = Client::builder(options)
        .capacity((MQTT_MAX_INFLIGHT * 2).max(32))
        .build();

    let connect_deadline = Instant::now() + MQTT_CONNECT_TIMEOUT;
    loop {
        let remaining = connect_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out connecting to MQTT broker");
        }
        match connection.recv_timeout(remaining) {
            Ok(Ok(Event::Incoming(Incoming::ConnAck(_)))) => break,
            Ok(Ok(_)) => continue,
            Ok(Err(error)) => return Err(error).context("MQTT broker connection error"),
            Err(_) => bail!("timed out connecting to MQTT broker"),
        }
    }

    let retained = PublishOptions::new(QoS::AtLeastOnce).retained();
    let mut pending = topics.iter();
    let total = topics.len();
    let mut inflight = 0usize;
    let mut acked = 0usize;
    let purge_deadline = Instant::now() + MQTT_PURGE_TIMEOUT;

    while acked < total {
        while inflight < MQTT_MAX_INFLIGHT {
            let Some(topic) = pending.next() else {
                break;
            };
            client
                .try_publish(topic, "", retained)
                .with_context(|| format!("failed to queue retained clear for '{topic}'"))?;
            inflight += 1;
        }
        let remaining = purge_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out waiting for MQTT broker acknowledgements ({acked}/{total})");
        }
        match connection.recv_timeout(remaining) {
            Ok(Ok(Event::Incoming(Incoming::PubAck(_)))) => {
                acked += 1;
                inflight = inflight.saturating_sub(1);
            }
            Ok(Ok(_)) => continue,
            Ok(Err(error)) => return Err(error).context("MQTT broker disconnected during cleanup"),
            Err(_) => bail!("timed out waiting for MQTT broker acknowledgements ({acked}/{total})"),
        }
    }

    let _ = client.try_disconnect();
    let disconnect_deadline = Instant::now() + MQTT_DISCONNECT_TIMEOUT;
    loop {
        let remaining = disconnect_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match connection.recv_timeout(remaining) {
            Ok(Ok(Event::Outgoing(Outgoing::Disconnect))) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(_)) => continue,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{
        fs,
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
        thread,
    };
    use tungstenite::Message as WsMessage;

    fn temp_dir(prefix: &str) -> Result<std::path::PathBuf> {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        Ok(dir)
    }

    fn read_mqtt_packet(stream: &mut impl Read) -> Result<(u8, Vec<u8>)> {
        let mut first = [0u8; 1];
        stream.read_exact(&mut first)?;
        let mut multiplier = 1usize;
        let mut length = 0usize;
        loop {
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte)?;
            length += usize::from(byte[0] & 0x7f) * multiplier;
            if (byte[0] & 0x80) == 0 {
                break;
            }
            multiplier *= 128;
        }
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body)?;
        Ok((first[0], body))
    }

    #[test]
    fn cleanup_is_noop_and_preserves_unconfigured_config() -> Result<()> {
        let dir = temp_dir("hexa-uninstall-noop")?;
        let cfg = dir.join("config.toml");
        fs::write(&cfg, "# Preserve this test config\n")?;

        let warnings = cleanup(&cfg);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(fs::read_to_string(&cfg)?, "# Preserve this test config\n");
        assert!(!dir.join("agent.log").exists());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn cleanup_purges_mqtt_and_all_home_assistant_resources() -> Result<()> {
        let mqtt_listener = TcpListener::bind("127.0.0.1:0")?;
        let mqtt_port = mqtt_listener.local_addr()?.port();
        let mqtt_topics: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mqtt_topics_srv = Arc::clone(&mqtt_topics);

        let mqtt_server = thread::spawn(move || -> Result<()> {
            let (mut stream, _) = mqtt_listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let (header, connect_body) = read_mqtt_packet(&mut stream)?;
            assert_eq!(header, 0x10); // CONNECT
            // Verify Last Will flag (bit 2 of connect flags) is NOT set.
            let proto_len = u16::from_be_bytes([connect_body[0], connect_body[1]]) as usize;
            let connect_flags = connect_body[2 + proto_len + 1];
            assert_eq!(connect_flags & 0x04, 0, "cleanup must not set a Last Will");
            stream.write_all(&[0x20, 2, 0, 0])?; // CONNACK

            loop {
                let (header, body) = match read_mqtt_packet(&mut stream) {
                    Ok(pkt) => pkt,
                    Err(_) => break,
                };
                match header & 0xf0 {
                    0x30 => {
                        let topic_len = u16::from_be_bytes([body[0], body[1]]) as usize;
                        let topic = std::str::from_utf8(&body[2..2 + topic_len])?.to_owned();
                        let qos = (header >> 1) & 0x03;
                        let retain = header & 0x01;
                        assert_eq!(retain, 1, "expected retained publish for {topic}");
                        assert_eq!(qos, 1, "expected QoS 1 publish for {topic}");
                        let pkt_id_offset = 2 + topic_len;
                        let pkt_id = [body[pkt_id_offset], body[pkt_id_offset + 1]];
                        let payload = &body[pkt_id_offset + 2..];
                        assert!(payload.is_empty(), "expected empty payload for {topic}");
                        mqtt_topics_srv.lock().unwrap().push(topic);
                        stream.write_all(&[0x40, 2, pkt_id[0], pkt_id[1]])?; // PUBACK
                    }
                    0xe0 => break, // DISCONNECT
                    _ => {}
                }
            }
            Ok(())
        });

        let ha_listener = TcpListener::bind("127.0.0.1:0")?;
        let ha_port = ha_listener.local_addr()?.port();
        let ha_calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ha_ws_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let ha_calls_srv = Arc::clone(&ha_calls);
        let ha_ws_calls_srv = Arc::clone(&ha_ws_calls);

        let ha_server = thread::spawn(move || -> Result<()> {
            // Expected sequence:
            // 1. WS inspect (devices + entities -> returns extra old custom command button)
            // 2. REST: GET power automation -> DELETE power automation
            // 3. REST: GET config_entries (wake) -> DELETE wake entry
            // 4. REST: GET notify script -> DELETE notify script
            // 5. REST: GET config_entries (mpd) -> DELETE mpd entry
            // 6. WS purge (devices + entities -> entity remove + device remove fallback)
            let handle_ws = |stream: std::net::TcpStream,
                             ws_calls: &Arc<Mutex<Vec<Value>>>,
                             is_purge: bool|
             -> Result<()> {
                let mut ws = tungstenite::accept(stream)?;
                ws.send(WsMessage::Text(r#"{"type":"auth_required"}"#.into()))?;
                let auth: Value = serde_json::from_str(ws.read()?.to_text()?)?;
                assert_eq!(auth["type"], "auth");
                ws.send(WsMessage::Text(r#"{"type":"auth_ok"}"#.into()))?;
                loop {
                    let msg = match ws.read() {
                        Ok(WsMessage::Text(t)) => t,
                        Ok(WsMessage::Close(_)) | Err(_) => break,
                        _ => continue,
                    };
                    let req: Value = serde_json::from_str(&msg)?;
                    let id = req["id"].as_u64().unwrap();
                    if is_purge {
                        ws_calls.lock().unwrap().push(req.clone());
                    }
                    let resp = match req["type"].as_str() {
                        Some("config/device_registry/list") => json!({
                            "id": id,
                            "type": "result",
                            "success": true,
                            "result": [
                                {
                                    "id": "mqtt_dev_mac",
                                    "config_entries": ["mqtt_entry_1"],
                                    "identifiers": [["mqtt", "hexa_agent_mac"]]
                                },
                                {
                                    "id": "other_dev",
                                    "config_entries": ["other_entry"],
                                    "identifiers": [["mqtt", "someone_else"]]
                                }
                            ]
                        }),
                        Some("config/entity_registry/list") => json!({
                            "id": id,
                            "type": "result",
                            "success": true,
                            "result": [
                                {
                                    "entity_id": "button.mac_cmd_old_removed",
                                    "platform": "mqtt",
                                    "unique_id": "hexa_agent_mac_cmd_old_removed",
                                    "device_id": "mqtt_dev_mac"
                                },
                                {
                                    "entity_id": "switch.unrelated",
                                    "platform": "mqtt",
                                    "unique_id": "other_switch",
                                    "device_id": "other_dev"
                                }
                            ]
                        }),
                        Some("config/entity_registry/remove") => {
                            json!({"id": id, "type": "result", "success": true, "result": null})
                        }
                        // Simulate older HA rejecting new command so fallback is exercised.
                        Some("config/device_registry/remove") => {
                            json!({"id": id, "type": "result", "success": false, "error": {"code": "unknown_command"}})
                        }
                        Some("config/device_registry/remove_config_entry") => {
                            json!({"id": id, "type": "result", "success": true, "result": null})
                        }
                        other => panic!("unexpected WS request: {other:?}"),
                    };
                    ws.send(WsMessage::Text(resp.to_string().into()))?;
                }
                Ok(())
            };

            let mut ws_count = 0usize;
            for incoming in ha_listener.incoming() {
                let mut stream = incoming?;
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut peek = [0u8; 64];
                let n = stream.peek(&mut peek)?;
                let head = std::str::from_utf8(&peek[..n]).unwrap_or("");
                if head.starts_with("GET /api/websocket ") {
                    ws_count += 1;
                    handle_ws(stream, &ha_ws_calls_srv, ws_count == 2)?;
                    if ws_count == 2 {
                        break;
                    }
                    continue;
                }
                let mut reader = BufReader::new(stream.try_clone()?);
                let mut line = String::new();
                reader.read_line(&mut line)?;
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let target = parts.next().unwrap_or("").to_owned();
                let mut content_len = 0usize;
                loop {
                    line.clear();
                    if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut req_body = vec![0; content_len];
                    reader.read_exact(&mut req_body)?;
                }
                ha_calls_srv
                    .lock()
                    .unwrap()
                    .push(format!("{method} {target}"));
                let (status, resp_body) = match (method.as_str(), target.as_str()) {
                    ("GET", "/api/config/automation/config/hexagent_mac_wake") => (
                        "200 OK",
                        r#"{"description":"HexaAgent manages this MQTT wake action."}"#,
                    ),
                    ("DELETE", "/api/config/automation/config/hexagent_mac_wake") => {
                        ("200 OK", r#"{"result":"ok"}"#)
                    }
                    ("GET", "/api/config/script/config/hexa_agent_mac_notify") => (
                        "200 OK",
                        r#"{"description":"HexaAgent manages this desktop notification action."}"#,
                    ),
                    ("DELETE", "/api/config/script/config/hexa_agent_mac_notify") => {
                        ("200 OK", r#"{"result":"ok"}"#)
                    }
                    ("GET", "/api/config/config_entries/entry") => (
                        "200 OK",
                        r#"[{"domain":"wake_on_lan","entry_id":"wol_1"},{"domain":"mpd","entry_id":"mpd_1"}]"#,
                    ),
                    ("DELETE", "/api/config/config_entries/entry/wol_1")
                    | ("DELETE", "/api/config/config_entries/entry/mpd_1") => {
                        ("200 OK", r#"{"require_restart":false}"#)
                    }
                    _ => ("404 Not Found", r#"{"message":"not found"}"#),
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                )?;
            }
            Ok(())
        });

        let dir = temp_dir("hexa-uninstall-full")?;
        let cfg_path = dir.join("config.toml");
        let server_url = format!("http://127.0.0.1:{ha_port}/api/");
        let cfg = Config {
            host: "127.0.0.1".into(),
            port: mqtt_port,
            node: "mac".into(),
            custom_commands: vec![CustomCommand {
                id: "open_ha".into(),
                name: "Open HA".into(),
                icon: None,
                enabled: true,
                url: Some("https://homeassistant.local:8123".into()),
                program: None,
                args: Vec::new(),
                working_dir: None,
                keys: None,
                timeout_secs: None,
            }],
            ..Config::default()
        };
        cfg.save(&cfg_path)?;
        let ha_settings = HaSettings {
            url: format!("http://127.0.0.1:{ha_port}"),
            token: "test-ha-token".into(),
            ..HaSettings::default()
        };
        ha_settings.save(&cfg_path)?;
        fs::write(
            dir.join("home-assistant-power.json"),
            json!({"server": server_url, "node": "mac", "macs": ["00:11:22:33:44:55"], "ready": true})
                .to_string(),
        )?;
        fs::write(
            dir.join("home-assistant-wake.json"),
            json!({
                "server": server_url,
                "entries": [
                    {"mac": "00:11:22:33:44:55", "owned_entry": "wol_1"},
                    {"mac": "66:77:88:99:aa:bb", "owned_entry": null}
                ]
            })
            .to_string(),
        )?;
        fs::write(
            dir.join("home-assistant-notify-script.json"),
            json!({"server": server_url, "script_id": "hexa_agent_mac_notify"}).to_string(),
        )?;
        fs::write(
            dir.join("home-assistant-mpd.json"),
            json!({"server": server_url, "host": "127.0.0.1", "port": 6600, "owned_entry": "mpd_1"})
                .to_string(),
        )?;

        let warnings = cleanup(&cfg_path);
        mqtt_server.join().expect("mock mqtt thread")?;
        ha_server.join().expect("mock ha thread")?;

        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

        let published: BTreeSet<String> = mqtt_topics.lock().unwrap().iter().cloned().collect();
        for expected in [
            "homeassistant/switch/hexa_agent_mac/config",
            "homeassistant/switch/hexa_agent_mac_power/config",
            "homeassistant/button/hexa_agent_mac_shutdown/config",
            "homeassistant/button/hexa_agent_mac_cmd_open_ha/config",
            "homeassistant/button/hexa_agent_mac_cmd_old_removed/config",
            "homeassistant/notify/hexa_agent_mac/config",
            "homeassistant/sensor/hexa_agent_mac_cpu_usage/config",
            "hexa-agent/mac/availability",
            "hexa-agent/mac/state",
            "hexa-agent/mac/system/state",
            "hexa-agent/mac/media_player/state",
        ] {
            assert!(
                published.contains(expected),
                "missing cleared topic {expected}"
            );
        }

        let rest_calls = ha_calls.lock().unwrap().clone();
        for expected in [
            "DELETE /api/config/automation/config/hexagent_mac_wake",
            "DELETE /api/config/config_entries/entry/wol_1",
            "DELETE /api/config/script/config/hexa_agent_mac_notify",
            "DELETE /api/config/config_entries/entry/mpd_1",
        ] {
            assert!(
                rest_calls.iter().any(|c| c == expected),
                "missing HA REST call {expected} in {rest_calls:?}"
            );
        }

        let ws_calls = ha_ws_calls.lock().unwrap().clone();
        assert!(ws_calls.iter().any(|r| {
            r["type"] == "config/entity_registry/remove"
                && r["entity_id"] == "button.mac_cmd_old_removed"
        }));
        assert!(ws_calls.iter().any(|r| {
            r["type"] == "config/device_registry/remove_config_entry"
                && r["device_id"] == "mqtt_dev_mac"
                && r["config_entry_id"] == "mqtt_entry_1"
        }));
        assert!(
            !ws_calls
                .iter()
                .any(|r| r["entity_id"] == "switch.unrelated" || r["device_id"] == "other_dev")
        );

        // Registration markers are removed, while user config.toml stays intact.
        for marker in [
            "home-assistant-power.json",
            "home-assistant-wake.json",
            "home-assistant-notify-script.json",
            "home-assistant-mpd.json",
        ] {
            assert!(
                !dir.join(marker).exists(),
                "marker {marker} should be removed"
            );
        }
        assert!(cfg_path.exists());

        let _ = crate::keychain::delete("home-assistant-token");
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn cleanup_still_runs_ha_cleanup_when_mqtt_is_unreachable() -> Result<()> {
        // Bind and immediately drop a TCP port so MQTT connection fails fast with connection refused.
        let closed_mqtt_port = {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.local_addr()?.port()
        };

        let ha_listener = TcpListener::bind("127.0.0.1:0")?;
        let ha_port = ha_listener.local_addr()?.port();
        let ha_deleted: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ha_deleted_srv = Arc::clone(&ha_deleted);

        let ha_server = thread::spawn(move || -> Result<()> {
            let mut ws_count = 0usize;
            for incoming in ha_listener.incoming() {
                let mut stream = incoming?;
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut peek = [0u8; 64];
                let n = stream.peek(&mut peek)?;
                let head = std::str::from_utf8(&peek[..n]).unwrap_or("");
                if head.starts_with("GET /api/websocket ") {
                    ws_count += 1;
                    let mut ws = tungstenite::accept(stream)?;
                    ws.send(WsMessage::Text(r#"{"type":"auth_required"}"#.into()))?;
                    let _ = ws.read()?;
                    ws.send(WsMessage::Text(r#"{"type":"auth_ok"}"#.into()))?;
                    loop {
                        let msg = match ws.read() {
                            Ok(WsMessage::Text(t)) => t,
                            Ok(WsMessage::Close(_)) | Err(_) => break,
                            _ => continue,
                        };
                        let req: Value = serde_json::from_str(&msg)?;
                        let id = req["id"].as_u64().unwrap();
                        let resp = match req["type"].as_str() {
                            Some("config/device_registry/list") => json!({
                                "id": id,
                                "type": "result",
                                "success": true,
                                "result": [{
                                    "id": "mqtt_dev_pc",
                                    "config_entries": ["mqtt_entry"],
                                    "identifiers": [["mqtt", "hexa_agent_pc"]]
                                }]
                            }),
                            Some("config/entity_registry/list") => {
                                json!({"id": id, "type": "result", "success": true, "result": []})
                            }
                            Some("config/device_registry/remove") => {
                                ha_deleted_srv
                                    .lock()
                                    .unwrap()
                                    .push(req["device_id"].as_str().unwrap_or("").to_owned());
                                json!({"id": id, "type": "result", "success": true, "result": null})
                            }
                            other => panic!("unexpected WS request: {other:?}"),
                        };
                        ws.send(WsMessage::Text(resp.to_string().into()))?;
                    }
                    if ws_count == 2 {
                        break;
                    }
                    continue;
                }
                let mut reader = BufReader::new(stream.try_clone()?);
                let mut line = String::new();
                reader.read_line(&mut line)?;
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let target = parts.next().unwrap_or("").to_owned();
                loop {
                    line.clear();
                    if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                        break;
                    }
                }
                let (status, resp_body) = match (method.as_str(), target.as_str()) {
                    ("GET", "/api/config/script/config/hexa_agent_pc_notify") => (
                        "200 OK",
                        r#"{"description":"HexaAgent manages this desktop notification action."}"#,
                    ),
                    ("DELETE", "/api/config/script/config/hexa_agent_pc_notify") => {
                        ha_deleted_srv.lock().unwrap().push(target.clone());
                        ("200 OK", r#"{"result":"ok"}"#)
                    }
                    _ => ("404 Not Found", r#"{"message":"not found"}"#),
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                )?;
            }
            Ok(())
        });

        let dir = temp_dir("hexa-uninstall-mqtt-down")?;
        let cfg_path = dir.join("config.toml");
        Config {
            host: "127.0.0.1".into(),
            port: closed_mqtt_port,
            node: "pc".into(),
            ..Config::default()
        }
        .save(&cfg_path)?;
        HaSettings {
            url: format!("http://127.0.0.1:{ha_port}"),
            token: "test-ha-token".into(),
            ..HaSettings::default()
        }
        .save(&cfg_path)?;

        let warnings = cleanup(&cfg_path);
        ha_server.join().expect("mock ha thread")?;

        assert_eq!(
            warnings.len(),
            1,
            "expected only MQTT warning: {warnings:?}"
        );
        assert!(warnings[0].starts_with("MQTT cleanup failed:"));
        let deleted = ha_deleted.lock().unwrap().clone();
        assert!(
            deleted
                .iter()
                .any(|d| d == "/api/config/script/config/hexa_agent_pc_notify")
        );
        assert!(deleted.iter().any(|d| d == "mqtt_dev_pc"));

        let _ = crate::keychain::delete("home-assistant-token");
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
