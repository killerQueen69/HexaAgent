//! Inbound Home Assistant → desktop notifications with optional images and action buttons.
use super::{
    Message, Q, RETAINED, apply_category, create_private_temp_file, mqtt_device, mqtt_origin,
    resolve_ha_resource_url,
};
use crate::{
    home_assistant::Settings as HaSettings,
    logging::log,
    mqtt_config::{Config, Entity},
    worker_permit::WorkerPermit,
};
use anyhow::{Context, Result, ensure};
use rumqttc::{Client, Publish, PublishOptions};
use serde::Deserialize;
use serde_json::json;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{atomic::AtomicUsize, mpsc},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(super) const MAX_PAYLOAD_BYTES: usize = 16 * 1024;
const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ACTIONS: usize = 4;
const MAX_IMAGE_WORKERS: usize = 4;

static ACTIVE_IMAGE_WORKERS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationButton {
    pub id: String,
    pub title: String,
    pub reply: bool,
    pub placeholder: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundNotification {
    pub id: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub message: String,
    pub image_path: Option<PathBuf>,
    pub sound: bool,
    pub actions: Vec<NotificationButton>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationActionEvent {
    pub event_type: &'static str,
    pub notification_id: String,
    pub action_id: Option<String>,
    pub reply: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawButton {
    id: String,
    title: String,
    #[serde(default)]
    reply: bool,
    #[serde(default)]
    placeholder: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawPayload {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default = "default_true")]
    sound: bool,
    #[serde(default)]
    actions: Vec<RawButton>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParsedNotification {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) subtitle: Option<String>,
    pub(crate) message: String,
    pub(crate) image_url: Option<String>,
    pub(crate) sound: bool,
    pub(crate) actions: Vec<NotificationButton>,
}

pub(super) struct InboundNotify {
    pub(super) command_topic: String,
    event_topic: String,
    pub(super) subscribed: bool,
}

impl InboundNotify {
    pub(super) fn new(base: &str) -> Self {
        Self {
            command_topic: format!("{base}/notify/send"),
            event_topic: format!("{base}/notify/event"),
            subscribed: false,
        }
    }

    pub(super) fn enabled(cfg: &Config) -> bool {
        cfg.exposes(Entity::Notifications)
    }

    pub(super) fn discover(&self, client: &Client, cfg: &Config, availability: &str) -> Result<()> {
        let node = &cfg.node;
        let device = mqtt_device(cfg);
        let origin = mqtt_origin();
        let enabled = Self::enabled(cfg) && self.subscribed;

        let notify_payload = if enabled {
            let mut config = json!({
                "device": device,
                "origin": origin,
                "name": "Notifications",
                "icon": "mdi:bell-ring",
                "unique_id": format!("hexa_agent_{node}_notify"),
                "default_entity_id": format!("notify.{node}_notifications"),
                "command_topic": self.command_topic,
                "availability_topic": availability,
                "qos": 1,
            });
            apply_category(&mut config, Entity::Notifications.ha_category());
            config.to_string()
        } else {
            String::new()
        };
        client.try_publish(
            format!("homeassistant/notify/hexa_agent_{node}/config"),
            notify_payload,
            RETAINED,
        )?;

        let event_payload = if enabled {
            let mut config = json!({
                "device": device,
                "origin": origin,
                "name": "Notification action",
                "icon": "mdi:bell-check",
                "unique_id": format!("hexa_agent_{node}_notification_action"),
                "default_entity_id": format!("event.{node}_notification_action"),
                "state_topic": self.event_topic,
                "event_types": ["action", "reply", "dismissed"],
                "availability_topic": availability,
                "qos": 1,
            });
            apply_category(&mut config, Entity::Notifications.ha_category());
            config.to_string()
        } else {
            String::new()
        };
        client.try_publish(
            format!("homeassistant/event/hexa_agent_{node}_notification_action/config"),
            event_payload,
            RETAINED,
        )?;
        Ok(())
    }

    pub(super) fn handle_publish(
        &self,
        message: &Publish,
        ha: &HaSettings,
        log_path: &Path,
        tx: &mpsc::Sender<Message>,
    ) {
        if message.retain || message.payload.len() > MAX_PAYLOAD_BYTES {
            return;
        }
        let Some(parsed) = parse_payload(&message.payload, SystemTime::now()) else {
            return;
        };
        if let Some(image_url) = parsed.image_url {
            if let Some(permit) =
                WorkerPermit::try_acquire(&ACTIVE_IMAGE_WORKERS, MAX_IMAGE_WORKERS)
            {
                let ha = ha.clone();
                let log_path = log_path.to_owned();
                let tx = tx.clone();
                let _ = std::thread::Builder::new()
                    .name("notify-image".into())
                    .spawn(move || {
                        let _permit = permit;
                        let image_path = match fetch_image(&image_url, &ha) {
                            Ok(path) => Some(path),
                            Err(error) => {
                                log(
                                    &log_path,
                                    &format!("Notification image fetch failed: {error:#}"),
                                );
                                None
                            }
                        };
                        let _ = tx.send(Message::InboundNotification(InboundNotification {
                            id: parsed.id,
                            title: parsed.title,
                            subtitle: parsed.subtitle,
                            message: parsed.message,
                            image_path,
                            sound: parsed.sound,
                            actions: parsed.actions,
                        }));
                    });
                return;
            }
            log(
                log_path,
                "Notification image skipped: concurrent download limit reached",
            );
        }
        let _ = tx.send(Message::InboundNotification(InboundNotification {
            id: parsed.id,
            title: parsed.title,
            subtitle: parsed.subtitle,
            message: parsed.message,
            image_path: None,
            sound: parsed.sound,
            actions: parsed.actions,
        }));
    }

    pub(super) fn publish_action(
        &self,
        client: &Client,
        log_path: &Path,
        event: &NotificationActionEvent,
    ) {
        let payload = json!({
            "event_type": event.event_type,
            "notification_id": event.notification_id,
            "action_id": event.action_id,
            "reply": event.reply,
        });
        if let Err(error) = client.try_publish(
            &self.event_topic,
            payload.to_string(),
            PublishOptions::new(Q),
        ) {
            log(
                log_path,
                &format!("MQTT notification action event failed to queue: {error:#}"),
            );
        }
    }
}

fn sanitize_id(raw: &str) -> Option<String> {
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(64)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

fn sanitize_text(raw: &str, max_chars: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clean: String = trimmed
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(max_chars)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

pub(crate) fn parse_payload(payload: &[u8], now: SystemTime) -> Option<ParsedNotification> {
    if payload.is_empty() || payload.len() > MAX_PAYLOAD_BYTES {
        return None;
    }
    let text = std::str::from_utf8(payload).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let default_id = format!(
        "ha-{}",
        now.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros()
    );
    if text.starts_with('{') {
        let raw: RawPayload = serde_json::from_str(text).ok()?;
        let id = raw
            .id
            .as_deref()
            .or(raw.tag.as_deref())
            .and_then(sanitize_id)
            .unwrap_or(default_id);
        let title = raw
            .title
            .as_deref()
            .and_then(|t| sanitize_text(t, 128))
            .unwrap_or_else(|| "HexaAgent".into());
        let subtitle = raw.subtitle.as_deref().and_then(|s| sanitize_text(s, 128));
        let message = raw
            .message
            .as_deref()
            .and_then(|m| sanitize_text(m, 1024))
            .unwrap_or_default();
        if message.is_empty() && title == "HexaAgent" {
            return None;
        }
        let image_url = raw
            .image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 2048)
            .map(ToOwned::to_owned);
        let mut actions = Vec::new();
        for button in raw.actions.into_iter().take(MAX_ACTIONS) {
            let Some(btn_id) = sanitize_id(&button.id) else {
                continue;
            };
            let Some(btn_title) = sanitize_text(&button.title, 64) else {
                continue;
            };
            if actions
                .iter()
                .any(|existing: &NotificationButton| existing.id == btn_id)
            {
                continue;
            }
            actions.push(NotificationButton {
                id: btn_id,
                title: btn_title,
                reply: button.reply,
                placeholder: button
                    .placeholder
                    .as_deref()
                    .and_then(|p| sanitize_text(p, 64)),
            });
        }
        Some(ParsedNotification {
            id,
            title,
            subtitle,
            message,
            image_url,
            sound: raw.sound,
            actions,
        })
    } else {
        let message = sanitize_text(text, 1024)?;
        Some(ParsedNotification {
            id: default_id,
            title: "HexaAgent".into(),
            subtitle: None,
            message,
            image_url: None,
            sound: true,
            actions: Vec::new(),
        })
    }
}

fn resolve_image_url(raw: &str, ha: &HaSettings) -> Result<(url::Url, bool)> {
    resolve_ha_resource_url(raw, ha, "notification image")
}

fn detect_image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

fn fetch_image(raw_url: &str, ha: &HaSettings) -> Result<PathBuf> {
    let (url, attach_ha_auth) = resolve_image_url(raw_url, ha)?;
    let agent = crate::home_assistant::http_client()?;
    let mut request = agent.get(url.as_str());
    if attach_ha_auth && !ha.token.is_empty() {
        request = request.set("Authorization", &format!("Bearer {}", ha.token));
    }
    let response = request
        .call()
        .map_err(|err| anyhow::anyhow!("Image HTTP request failed: {err}"))?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take((MAX_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .context("Could not read notification image")?;
    ensure!(
        bytes.len() <= MAX_IMAGE_BYTES,
        "Notification image exceeds 4 MiB limit"
    );
    let ext = detect_image_extension(&bytes)
        .ok_or_else(|| anyhow::anyhow!("Notification image is not PNG, JPEG, GIF, or WebP"))?;
    let (mut file, path) =
        create_private_temp_file("hexa-agent-notify", "img", ext, Duration::from_secs(600))?;
    file.write_all(&bytes)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_text_and_rich_json_notifications() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let plain = parse_payload(b"Washer finished!", now).unwrap();
        assert_eq!(plain.title, "HexaAgent");
        assert_eq!(plain.message, "Washer finished!");
        assert!(plain.sound);
        assert!(plain.actions.is_empty());

        let rich = parse_payload(
            br#"{
                "id": "front-door-1",
                "title": "Front Door",
                "subtitle": "Camera 1",
                "message": "Motion detected",
                "image": "/api/camera_proxy/camera.front_door",
                "sound": false,
                "actions": [
                    {"id": "unlock", "title": "Unlock"},
                    {"id": "reply", "title": "Reply", "reply": true, "placeholder": "Say hi"}
                ]
            }"#,
            now,
        )
        .unwrap();
        assert_eq!(rich.id, "front-door-1");
        assert_eq!(rich.title, "Front Door");
        assert_eq!(rich.subtitle.as_deref(), Some("Camera 1"));
        assert_eq!(rich.message, "Motion detected");
        assert_eq!(
            rich.image_url.as_deref(),
            Some("/api/camera_proxy/camera.front_door")
        );
        assert!(!rich.sound);
        assert_eq!(rich.actions.len(), 2);
        assert!(rich.actions[1].reply);
        assert_eq!(rich.actions[1].placeholder.as_deref(), Some("Say hi"));
    }

    #[test]
    fn image_url_resolution_attaches_ha_auth_only_for_matching_origin() {
        let ha = HaSettings {
            url: "http://ha.local:8123".into(),
            token: "secret-token".into(),
            ..HaSettings::default()
        };
        let (rel, auth) = resolve_image_url("/api/camera_proxy/cam1", &ha).unwrap();
        assert_eq!(rel.as_str(), "http://ha.local:8123/api/camera_proxy/cam1");
        assert!(auth);

        let (ext, auth) = resolve_image_url("https://example.com/pic.png", &ha).unwrap();
        assert_eq!(ext.as_str(), "https://example.com/pic.png");
        assert!(!auth);

        assert!(resolve_image_url("file:///etc/passwd", &ha).is_err());
        assert!(resolve_image_url("http://user:pass@ha.local:8123/x.png", &ha).is_err());
    }

    #[test]
    fn detects_supported_image_magic_bytes() {
        assert_eq!(
            detect_image_extension(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            Some("png")
        );
        assert_eq!(
            detect_image_extension(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("jpg")
        );
        assert_eq!(detect_image_extension(b"GIF89a..."), Some("gif"));
        assert_eq!(detect_image_extension(b"RIFF1234WEBP"), Some("webp"));
        assert_eq!(detect_image_extension(b"<html>nope</html>"), None);
    }
}
