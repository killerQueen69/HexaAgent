//! Auto-provision a Home Assistant script with rich GUI fields for inbound desktop notifications.
use super::{Settings, api_url, checked_node, get_optional_json, mutate_config_resource};
use crate::atomic_file;
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Mutex};

const OWNER: &str = "HexaAgent manages this desktop notification action.";
const REGISTRATION_FILE: &str = "home-assistant-notify-script.json";
static SYNC_LOCK: Mutex<()> = Mutex::new(());

#[derive(Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
struct Registration {
    server: String,
    script_id: String,
}

pub(crate) fn registered_node(path: &Path) -> Option<String> {
    let reg = read_registration(&path.with_file_name(REGISTRATION_FILE)).ok()??;
    let node = reg
        .script_id
        .strip_prefix("hexa_agent_")?
        .strip_suffix("_notify")?;
    (!node.is_empty()).then(|| node.to_owned())
}

pub(crate) fn cleanup(
    path: &Path,
    settings: &Settings,
    nodes: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let _lock = SYNC_LOCK
        .lock()
        .map_err(|_| anyhow!("Home Assistant notification script sync is unavailable"))?;
    if !settings.configured() {
        return Ok(());
    }
    let file = path.with_file_name(REGISTRATION_FILE);
    let previous = read_registration(&file)?;
    let server = api_url(settings, "")?;
    let mut script_ids = std::collections::BTreeSet::new();
    let mut owned_on_server = false;
    if let Some(prev) = &previous
        && prev.server == server
    {
        owned_on_server = true;
        if !prev.script_id.is_empty() {
            script_ids.insert(prev.script_id.clone());
        }
    }
    for node in nodes {
        if checked_node(node, "Invalid notification script node").is_ok() {
            script_ids.insert(script_id_for(node));
        }
    }
    let mut first_error = None;
    for id in script_ids {
        if let Err(error) = remove(settings, &id)
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    if owned_on_server {
        let _ = fs::remove_file(&file);
    }
    Ok(())
}

pub(crate) fn sync(path: &Path, settings: &Settings, node: &str, enabled: bool) -> Result<()> {
    let _lock = SYNC_LOCK
        .lock()
        .map_err(|_| anyhow!("Home Assistant notification script sync is unavailable"))?;
    checked_node(node, "Invalid notification script node")?;
    if !settings.configured() {
        return Ok(());
    }
    let file = path.with_file_name(REGISTRATION_FILE);
    let previous = read_registration(&file)?;
    let server = api_url(settings, "")?;
    let script_id = script_id_for(node);

    if !enabled {
        if let Some(prev) = previous {
            if prev.server == server {
                remove(settings, &prev.script_id)?;
            }
            let _ = fs::remove_file(&file);
        }
        return Ok(());
    }

    if let Some(prev) = &previous
        && prev.server == server
        && prev.script_id != script_id
    {
        let _ = remove(settings, &prev.script_id);
    }

    ensure_script(settings, &script_id, node)?;
    let record = Registration { server, script_id };
    if previous.as_ref() != Some(&record) {
        atomic_file::replace(&file, &serde_json::to_vec(&record)?)?;
    }
    Ok(())
}

fn script_id_for(node: &str) -> String {
    format!("hexa_agent_{node}_notify")
}

fn display_name(node: &str) -> &str {
    match node {
        "pc" => "PC",
        "mac" => "Mac",
        "linux" => "Linux",
        other => other,
    }
}

fn ensure_script(settings: &Settings, id: &str, node: &str) -> Result<()> {
    let desired = definition(node);
    if let Some(existing) = get(settings, id)? {
        if existing["description"] != OWNER {
            return Err(anyhow!(
                "Home Assistant script '{id}' is already in use by another configuration"
            ));
        }
        if existing == desired {
            return Ok(());
        }
    }
    request(settings, "POST", id, Some(desired))
}

fn remove(settings: &Settings, id: &str) -> Result<()> {
    let Some(existing) = get(settings, id)? else {
        return Ok(());
    };
    if existing["description"] != OWNER {
        return Ok(());
    }
    request(settings, "DELETE", id, None)
}

fn definition(node: &str) -> Value {
    let display = display_name(node);
    let notify_entity = format!("notify.{node}_notifications");
    let payload_template = concat!(
        "{% set body = {'message': message, 'sound': sound | default(true)} %}",
        "{% if title is defined and title %}{% set body = body | combine({'title': title}) %}{% endif %}",
        "{% if subtitle is defined and subtitle %}{% set body = body | combine({'subtitle': subtitle}) %}{% endif %}",
        "{% if image is defined and image %}{% set body = body | combine({'image': image}) %}{% endif %}",
        "{% if tag is defined and tag %}{% set body = body | combine({'id': tag}) %}{% endif %}",
        "{% if actions is defined and actions %}{% set body = body | combine({'actions': actions}) %}{% endif %}",
        "{{ body | to_json }}"
    );
    json!({
        "alias": format!("Notify HexaAgent {display}"),
        "description": OWNER,
        "icon": "mdi:bell-ring",
        "mode": "parallel",
        "max": 10,
        "fields": {
            "message": {
                "name": "Message",
                "description": "Notification body text.",
                "required": true,
                "example": "Motion detected at the front door",
                "selector": { "text": { "multiline": true } }
            },
            "title": {
                "name": "Title",
                "description": "Optional notification title.",
                "example": "Front Door",
                "selector": { "text": {} }
            },
            "subtitle": {
                "name": "Subtitle",
                "description": "Optional secondary header line.",
                "selector": { "text": {} }
            },
            "image": {
                "name": "Image URL",
                "description": "Optional http(s) URL or relative HA path (e.g. /api/camera_proxy/camera.front_door).",
                "selector": { "text": {} }
            },
            "sound": {
                "name": "Play sound",
                "description": "Play the default desktop notification sound.",
                "default": true,
                "selector": { "boolean": {} }
            },
            "tag": {
                "name": "Tag / ID",
                "description": "Optional ID to replace an earlier notification and correlate button replies.",
                "selector": { "text": {} }
            },
            "actions": {
                "name": "Action buttons",
                "description": "Optional list of buttons: [{id, title, reply?, placeholder?}].",
                "selector": { "object": {} }
            }
        },
        "sequence": [
            {
                "action": "notify.send_message",
                "target": {
                    "entity_id": notify_entity
                },
                "data": {
                    "message": payload_template
                }
            }
        ]
    })
}

fn read_registration(path: &Path) -> Result<Option<Registration>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn get(settings: &Settings, id: &str) -> Result<Option<Value>> {
    get_optional_json(settings, &format!("config/script/config/{id}"))
}

fn request(settings: &Settings, method: &str, id: &str, body: Option<Value>) -> Result<()> {
    mutate_config_resource(
        settings,
        method,
        &format!("config/script/config/{id}"),
        body,
        "Home Assistant did not confirm the notification script change",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex as StdMutex},
        thread,
    };

    #[test]
    fn definition_includes_rich_fields_and_notify_entity() {
        let def = definition("mac");
        assert_eq!(def["alias"], "Notify HexaAgent Mac");
        assert_eq!(def["description"], OWNER);
        assert_eq!(def["sequence"][0]["action"], "notify.send_message");
        assert_eq!(
            def["sequence"][0]["target"]["entity_id"],
            "notify.mac_notifications"
        );
        for field in [
            "message", "title", "subtitle", "image", "sound", "tag", "actions",
        ] {
            assert!(def["fields"].get(field).is_some(), "missing field {field}");
        }
    }

    #[test]
    fn sync_creates_reuses_and_removes_owned_script() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let stored: Arc<StdMutex<Option<Value>>> = Arc::new(StdMutex::new(None));
        let calls: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let stored_srv = Arc::clone(&stored);
        let calls_srv = Arc::clone(&calls);

        let server = thread::spawn(move || {
            for stream in listener.incoming().take(5) {
                let Ok(mut stream) = stream else { break };
                let mut buf = vec![0u8; 16 * 1024];
                let mut total = 0;
                while total < buf.len() {
                    let Ok(n) = stream.read(&mut buf[total..]) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    total += n;
                    let text = String::from_utf8_lossy(&buf[..total]);
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let cl = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if body.len() >= cl {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&buf[..total]);
                let first_line = req.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                calls_srv.lock().unwrap().push(format!("{method} {target}"));
                let body = req.split_once("\r\n\r\n").map_or("", |(_, b)| b);

                let (status, resp_body) = match method {
                    "GET" => match stored_srv.lock().unwrap().as_ref() {
                        Some(val) => ("200 OK", val.to_string()),
                        None => ("404 Not Found", r#"{"message":"not found"}"#.into()),
                    },
                    "POST" => {
                        let parsed: Value = serde_json::from_str(body).unwrap();
                        *stored_srv.lock().unwrap() = Some(parsed);
                        ("200 OK", r#"{"result":"ok"}"#.into())
                    }
                    "DELETE" => {
                        *stored_srv.lock().unwrap() = None;
                        ("200 OK", r#"{"result":"ok"}"#.into())
                    }
                    _ => ("405 Method Not Allowed", "{}".into()),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "hexa-notify-script-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let cfg_path = dir.join("config.toml");
        let settings = Settings {
            url: format!("http://127.0.0.1:{port}"),
            token: "test-token".into(),
            ..Settings::default()
        };

        let result = (|| -> Result<()> {
            // Disabled with no registration makes zero requests.
            sync(&cfg_path, &settings, "mac", false)?;
            assert!(calls.lock().unwrap().is_empty());

            // Enable creates script via GET (404) + POST.
            sync(&cfg_path, &settings, "mac", true)?;
            assert!(stored.lock().unwrap().is_some());
            assert!(cfg_path.with_file_name(REGISTRATION_FILE).exists());

            // Second sync is idempotent (GET only, no extra POST).
            sync(&cfg_path, &settings, "mac", true)?;
            assert_eq!(
                *calls.lock().unwrap(),
                vec![
                    "GET /api/config/script/config/hexa_agent_mac_notify",
                    "POST /api/config/script/config/hexa_agent_mac_notify",
                    "GET /api/config/script/config/hexa_agent_mac_notify",
                ]
            );

            // Disable removes owned script via GET + DELETE and clears marker.
            sync(&cfg_path, &settings, "mac", false)?;
            assert!(stored.lock().unwrap().is_none());
            assert!(!cfg_path.with_file_name(REGISTRATION_FILE).exists());
            Ok(())
        })();

        let _ = server.join();
        let _ = fs::remove_dir_all(dir);
        result
    }
}
