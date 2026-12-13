//! Opt-in Home Assistant commands for the current desktop session.
use super::{
    Message, Q, RETAINED, RemoteActionEvent, RemoteActionKind, is_fresh_request_id, mqtt_device,
    mqtt_origin, power_os,
};
use crate::{logging::log, mqtt_config::Config};
use anyhow::Result;
use rumqttc::{Client, Publish, PublishOptions};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime},
};

pub(crate) const SHUTDOWN_COUNTDOWN_SECS: u8 = 5;

const COMMAND_TEMPLATE: &str =
    r#"{{ {"action": value, "id": (as_timestamp(now()) * 1000000) | int} | to_json }}"#;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Lock,
    Shutdown,
    Sleep,
    Restart,
    DisplayOff,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Lock => "lock",
            Self::Shutdown => "shutdown",
            Self::Sleep => "sleep",
            Self::Restart => "restart",
            Self::DisplayOff => "display_off",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Lock => "Lock",
            Self::Shutdown => "Shutdown",
            Self::Sleep => "Sleep",
            Self::Restart => "Restart",
            Self::DisplayOff => "Display off",
        }
    }

    fn setting(self, cfg: &Config) -> Option<bool> {
        match self {
            Self::Lock => cfg.remote_lock,
            Self::Shutdown => cfg.remote_shutdown,
            Self::Sleep => cfg.remote_sleep,
            Self::Restart => cfg.remote_restart,
            Self::DisplayOff => cfg.remote_display_off,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    action: Action,
    // Home Assistant's UTC timestamp in microseconds is also the request ID.
    id: u64,
}

impl Request {
    pub(super) fn label(&self) -> &'static str {
        self.action.label()
    }

    fn parse(message: &Publish, cfg: &Config, now: SystemTime, last_id: u64) -> Option<Self> {
        if message.retain || message.payload.len() > 128 {
            return None;
        }
        let request: Self = serde_json::from_slice(&message.payload).ok()?;
        if request.action.setting(cfg) != Some(true)
            || !is_fresh_request_id(request.id, last_id, now)
        {
            return None;
        }
        Some(request)
    }
}

struct ShutdownCountdown {
    generation: u64,
    request: Request,
    execute_at: Instant,
}

pub(super) struct Power {
    pub(super) command_topic: String,
    result_topic: String,
    pub(super) subscribed: bool,
    pending: bool,
    last_id: u64,
    cooldown: Option<Instant>,
    shutdown: Option<ShutdownCountdown>,
}

impl Power {
    pub(super) fn new(base: &str) -> Self {
        Self {
            command_topic: format!("{base}/power/set"),
            result_topic: format!("{base}/power/result"),
            subscribed: false,
            pending: false,
            last_id: 0,
            cooldown: None,
            shutdown: None,
        }
    }

    pub(super) fn enabled(cfg: &Config) -> bool {
        cfg.any_remote_power()
    }

    pub(super) fn discover(
        &self,
        client: &Client,
        cfg: &Config,
        availability: &str,
        ready: bool,
    ) -> Result<()> {
        for (topic, payload) in self.discovery_messages(cfg, availability, ready) {
            client.try_publish(topic, payload, RETAINED)?;
        }
        Ok(())
    }

    fn discovery_messages(
        &self,
        cfg: &Config,
        availability: &str,
        ready: bool,
    ) -> Vec<(String, String)> {
        let node = &cfg.node;
        let device = mqtt_device(cfg);
        let origin = mqtt_origin();
        let mut messages = Vec::new();
        for (action, label, icon, device_class) in [
            (Action::Lock, "Lock screen", "mdi:lock", None),
            (Action::Sleep, "Sleep", "mdi:power-sleep", None),
            (Action::DisplayOff, "Display off", "mdi:monitor-off", None),
            (Action::Restart, "Restart", "mdi:restart", Some("restart")),
            (Action::Shutdown, "Shutdown", "mdi:power", None),
        ] {
            let Some(enabled) = action.setting(cfg) else {
                continue;
            };
            let enabled = enabled && self.subscribed;
            let action = action.name();
            let topic = format!("homeassistant/button/hexa_agent_{node}_{action}/config");
            let payload = if enabled {
                let mut config = json!({
                    "name": label,
                    "device": device,
                    "origin": origin,
                    "unique_id": format!("hexa_agent_{node}_{action}"),
                    "default_entity_id": format!("button.{node}_{action}"),
                    "command_topic": self.command_topic,
                    "command_template": COMMAND_TEMPLATE,
                    "payload_press": action,
                    "availability_topic": availability,
                    "retain": false,
                    "qos": 0,
                    "icon": icon,
                });
                if let Some(device_class) = device_class {
                    config["device_class"] = json!(device_class);
                }
                config.to_string()
            } else {
                String::new()
            };
            messages.push((topic, payload));
        }

        if cfg.remote_wake.is_some() {
            // Clear retained topics from releases that routed wake through MQTT.
            messages.extend([
                (format!("hexa-agent/{node}/wake/config"), String::new()),
                (
                    format!("homeassistant/button/hexa_agent_{node}_wake/config"),
                    String::new(),
                ),
            ]);
        }
        if cfg.remote_wake.is_some() || cfg.mqtt_power_switch {
            let switch = if cfg.mqtt_power_switch && self.subscribed && ready {
                json!({
                    "name": "Power",
                    "unique_id": format!("hexa_agent_{node}_power"),
                    "default_entity_id": format!("switch.{node}_power"),
                    "device": device,
                    "origin": origin,
                    "command_topic": self.command_topic,
                    "command_template": COMMAND_TEMPLATE,
                    "payload_on": "wake",
                    "payload_off": "shutdown",
                    "state_topic": availability,
                    "state_on": "online",
                    "state_off": "offline",
                    "optimistic": false,
                    "retain": false,
                    "qos": 0,
                    "icon": "mdi:power",
                })
                .to_string()
            } else {
                String::new()
            };
            messages.push((
                format!("homeassistant/switch/hexa_agent_{node}_power/config"),
                switch,
            ));
        }
        messages
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.shutdown.as_ref().map(|countdown| countdown.execute_at)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        &mut self,
        message: &Publish,
        cfg: &Config,
        path: &Path,
        client: &Client,
        generation: u64,
        tx: &mpsc::Sender<Message>,
        now: Instant,
    ) -> Option<RemoteActionKind> {
        let request = Request::parse(message, cfg, SystemTime::now(), self.last_id)?;
        self.last_id = request.id;
        if self.pending || self.cooldown.is_some_and(|until| now < until) {
            self.publish_result(client, path, &request, "busy");
            return None;
        }
        if matches!(request.action, Action::Shutdown) {
            let execute_at = now + Duration::from_secs(u64::from(SHUTDOWN_COUNTDOWN_SECS));
            self.pending = true;
            self.cooldown = Some(execute_at);
            self.shutdown = Some(ShutdownCountdown {
                generation,
                request,
                execute_at,
            });
            return Some(RemoteActionKind::ShutdownCountdown(SHUTDOWN_COUNTDOWN_SECS));
        }
        let action = request.action;
        match Self::spawn_action(action, request.id, generation, tx) {
            Ok(()) => {
                self.pending = true;
                self.cooldown = Some(now + Duration::from_secs(5));
                Some(RemoteActionKind::Power(action.label()))
            }
            Err(error) => {
                log(
                    path,
                    &format!("Could not start remote {}: {error}", action.name()),
                );
                self.publish_result(client, path, &request, "failed");
                None
            }
        }
    }

    pub(super) fn tick(
        &mut self,
        now: Instant,
        path: &Path,
        client: Option<&Client>,
        generation: u64,
        tx: &mpsc::Sender<Message>,
    ) -> Option<RemoteActionEvent> {
        let (req_gen, request) = self.advance_shutdown(now)?;
        match Self::spawn_action(request.action, request.id, req_gen, tx) {
            Ok(()) => {
                self.cooldown = Some(now + Duration::from_secs(5));
                None
            }
            Err(error) => {
                log(
                    path,
                    &format!("Could not start remote {}: {error}", request.action.name()),
                );
                self.pending = false;
                self.cooldown = None;
                if let Some(client) = client.filter(|_| req_gen == generation) {
                    self.publish_result(client, path, &request, "failed");
                }
                Some(RemoteActionEvent {
                    kind: RemoteActionKind::Power(request.action.label()),
                    failed: true,
                })
            }
        }
    }

    pub(super) fn cancel_shutdown(
        &mut self,
        path: &Path,
        client: Option<&Client>,
        generation: u64,
    ) -> bool {
        let Some(countdown) = self.shutdown.take() else {
            return false;
        };
        self.pending = false;
        self.cooldown = None;
        log(path, "Remote shutdown cancelled");
        if let Some(client) = client.filter(|_| countdown.generation == generation) {
            self.publish_result(client, path, &countdown.request, "cancelled");
        }
        true
    }

    fn advance_shutdown(&mut self, now: Instant) -> Option<(u64, Request)> {
        if self.shutdown.as_ref().is_none_or(|c| now < c.execute_at) {
            return None;
        }
        let countdown = self.shutdown.take().expect("checked above");
        Some((countdown.generation, countdown.request))
    }

    fn spawn_action(
        action: Action,
        id: u64,
        generation: u64,
        tx: &mpsc::Sender<Message>,
    ) -> std::io::Result<()> {
        let tx = tx.clone();
        let task = match action {
            Action::Lock => power_os::lock,
            Action::Shutdown => power_os::shutdown,
            Action::Sleep => power_os::sleep,
            Action::Restart => power_os::restart,
            Action::DisplayOff => power_os::display_off,
        };
        thread::Builder::new()
            .name("desktop-power".into())
            .spawn(move || {
                let result = task();
                let _ = tx.send(Message::PowerResult(
                    generation,
                    Request { action, id },
                    result,
                ));
            })
            .map(|_| ())
    }

    pub(super) fn finish(
        &mut self,
        path: &Path,
        client: Option<&Client>,
        request: Request,
        result: Result<()>,
    ) {
        self.pending = false;
        let status = match result {
            Ok(()) => "accepted",
            Err(error) => {
                log(
                    path,
                    &format!("Remote {} failed: {error:#}", request.action.name()),
                );
                "failed"
            }
        };
        if let Some(client) = client {
            self.publish_result(client, path, &request, status);
        }
    }

    fn publish_result(&self, client: &Client, path: &Path, request: &Request, status: &str) {
        let payload = json!({"action": request.action, "id": request.id, "status": status});
        if let Err(error) = client.try_publish(
            &self.result_topic,
            payload.to_string(),
            PublishOptions::new(Q),
        ) {
            log(
                path,
                &format!("MQTT power result failed to queue: {error:#}"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumqttc::QoS;
    use std::time::UNIX_EPOCH;

    #[test]
    fn native_wake_clears_previous_discovery_and_matches_the_mac() {
        let mut power = Power::new("hexa-agent/pc");
        power.subscribed = true;
        let cfg = Config {
            node: "pc".into(),
            remote_shutdown: Some(true),
            remote_wake: Some(true),
            wake_mac: Some("00:11:22:33:44:55".into()),
            ..Config::default()
        };
        let availability = "hexa-agent/pc/availability";
        let discovery: std::collections::HashMap<_, _> = power
            .discovery_messages(&cfg, availability, false)
            .into_iter()
            .collect();
        let shutdown: serde_json::Value =
            serde_json::from_str(&discovery["homeassistant/button/hexa_agent_pc_shutdown/config"])
                .unwrap();
        assert_eq!(
            shutdown["device"]["connections"],
            json!([["mac", "00:11:22:33:44:55"]])
        );
        let multi_cfg = Config {
            wake_mac: Some("00:11:22:33:44:55, 66:77:88:99:aa:bb".into()),
            ..cfg
        };
        let multi_discovery: std::collections::HashMap<_, _> = power
            .discovery_messages(&multi_cfg, availability, false)
            .into_iter()
            .collect();
        let multi_shutdown: serde_json::Value = serde_json::from_str(
            &multi_discovery["homeassistant/button/hexa_agent_pc_shutdown/config"],
        )
        .unwrap();
        assert_eq!(
            multi_shutdown["device"]["connections"],
            json!([["mac", "00:11:22:33:44:55"], ["mac", "66:77:88:99:aa:bb"]])
        );
        assert_eq!(shutdown["availability_topic"], availability);
        for old_topic in [
            "homeassistant/button/hexa_agent_pc_wake/config",
            "homeassistant/switch/hexa_agent_pc_power/config",
            "hexa-agent/pc/wake/config",
        ] {
            assert!(discovery[old_topic].is_empty());
        }
    }

    #[test]
    fn combined_switch_requires_provisioned_wake_and_uses_live_state() {
        let mut power = Power::new("hexa-agent/pc");
        power.subscribed = true;
        let cfg = Config {
            node: "pc".into(),
            remote_wake: Some(true),
            wake_mac: Some("00:11:22:33:44:55".into()),
            remote_shutdown: Some(true),
            mqtt_power_switch: true,
            ..Config::default()
        };
        let topic = "homeassistant/switch/hexa_agent_pc_power/config";
        let availability = "hexa-agent/pc/availability";
        let find_switch = |power: &Power, ready| {
            power
                .discovery_messages(&cfg, availability, ready)
                .into_iter()
                .find(|(name, _)| name == topic)
                .unwrap()
                .1
        };
        assert!(find_switch(&power, false).is_empty());
        let switch: serde_json::Value = serde_json::from_str(&find_switch(&power, true)).unwrap();
        assert_eq!(switch["device"], mqtt_device(&cfg));
        assert_eq!(switch["command_topic"], power.command_topic);
        assert_eq!(switch["payload_on"], "wake");
        assert_eq!(switch["payload_off"], "shutdown");
        assert_eq!(switch["state_topic"], availability);
        assert_eq!(switch["optimistic"], false);
        assert!(switch.get("availability_topic").is_none());
        power.subscribed = false;
        assert!(find_switch(&power, true).is_empty());
    }

    #[test]
    fn remote_shutdown_requires_opt_in_and_a_fresh_nonretained_request() {
        let id = 30_000_000;
        let issued = UNIX_EPOCH + Duration::from_micros(id);
        let payload = json!({"action": "shutdown", "id": id}).to_string();
        let mut message = Publish::new("hexa-agent/pc/power/set", QoS::AtMostOnce, payload);
        let mut cfg = Config {
            remote_lock: Some(true),
            ..Config::default()
        };
        assert!(Request::parse(&message, &cfg, issued, 0).is_none());
        cfg.remote_shutdown = Some(true);
        assert!(Request::parse(&message, &cfg, issued, 0).is_some());
        assert!(Request::parse(&message, &cfg, issued, id).is_none());
        assert!(Request::parse(&message, &cfg, issued + Duration::from_secs(11), 0).is_none());
        assert!(Request::parse(&message, &cfg, issued - Duration::from_secs(3), 0).is_none());
        message.retain = true;
        assert!(Request::parse(&message, &cfg, issued, 0).is_none());

        for (action, enable) in [
            (
                "sleep",
                (|c: &mut Config| c.remote_sleep = Some(true)) as fn(&mut Config),
            ),
            ("restart", |c: &mut Config| c.remote_restart = Some(true)),
            ("display_off", |c: &mut Config| {
                c.remote_display_off = Some(true)
            }),
        ] {
            let payload = json!({"action": action, "id": id}).to_string();
            let msg = Publish::new("hexa-agent/pc/power/set", QoS::AtMostOnce, payload);
            let mut cfg = Config::default();
            assert!(Request::parse(&msg, &cfg, issued, 0).is_none(), "{action}");
            enable(&mut cfg);
            assert!(Request::parse(&msg, &cfg, issued, 0).is_some(), "{action}");
        }
    }

    #[test]
    fn power_discovery_assigns_categories_device_class_and_metadata() {
        let mut power = Power::new("hexa-agent/pc");
        power.subscribed = true;
        let cfg = Config {
            node: "pc".into(),
            remote_lock: Some(true),
            remote_sleep: Some(true),
            remote_display_off: Some(true),
            remote_restart: Some(true),
            remote_shutdown: Some(true),
            ..Config::default()
        };
        let discovery: std::collections::HashMap<_, _> = power
            .discovery_messages(&cfg, "hexa-agent/pc/availability", false)
            .into_iter()
            .collect();
        for action in ["lock", "sleep", "display_off", "restart", "shutdown"] {
            let payload: serde_json::Value = serde_json::from_str(
                &discovery[&format!("homeassistant/button/hexa_agent_pc_{action}/config")],
            )
            .unwrap();
            assert!(payload.get("entity_category").is_none(), "{action}");
            assert_eq!(payload["device"]["manufacturer"], "Hexa Tech");
            assert_eq!(payload["device"]["sw_version"], env!("CARGO_PKG_VERSION"));
            assert_eq!(payload["origin"]["name"], "HexaAgent");
        }
        let restart: serde_json::Value =
            serde_json::from_str(&discovery["homeassistant/button/hexa_agent_pc_restart/config"])
                .unwrap();
        assert_eq!(restart["device_class"], "restart");
        let shutdown: serde_json::Value =
            serde_json::from_str(&discovery["homeassistant/button/hexa_agent_pc_shutdown/config"])
                .unwrap();
        assert!(shutdown.get("device_class").is_none());
    }

    #[test]
    fn shutdown_counts_down_from_five_before_executing_and_can_be_cancelled() {
        let options = rumqttc::MqttOptions::new("hexa-test", ("127.0.0.1", 1883));
        let (client, _connection) = Client::builder(options).capacity(16).build();
        let (tx, _rx) = mpsc::channel();
        let cfg = Config {
            node: "pc".into(),
            remote_shutdown: Some(true),
            ..Config::default()
        };
        let path = Path::new("/tmp/hexa-power-test.toml");
        let fresh_id = || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_micros() as u64
        };
        let shutdown_msg = |id: u64| {
            Publish::new(
                "hexa-agent/pc/power/set",
                QoS::AtMostOnce,
                json!({"action": "shutdown", "id": id}).to_string(),
            )
        };

        // Waits the full 5 seconds without re-posting, then executes.
        let mut power = Power::new("hexa-agent/pc");
        let t0 = Instant::now();
        let id = fresh_id();
        assert_eq!(
            power.start(&shutdown_msg(id), &cfg, path, &client, 1, &tx, t0),
            Some(RemoteActionKind::ShutdownCountdown(5))
        );
        assert_eq!(power.deadline(), Some(t0 + Duration::from_secs(5)));
        // Duplicate/concurrent shutdown while counting down is rejected as busy.
        assert_eq!(
            power.start(&shutdown_msg(id + 1), &cfg, path, &client, 1, &tx, t0),
            None
        );
        // Before 5s has elapsed, shutdown does not execute.
        assert!(
            power
                .advance_shutdown(t0 + Duration::from_millis(4999))
                .is_none()
        );
        assert!(matches!(
            power.advance_shutdown(t0 + Duration::from_secs(5)),
            Some((1, req)) if matches!(req.action, Action::Shutdown) && req.id == id
        ));
        assert!(power.deadline().is_none());

        // Cancel mid-countdown prevents execution and is idempotent.
        let mut power = Power::new("hexa-agent/pc");
        let id = fresh_id();
        assert_eq!(
            power.start(&shutdown_msg(id), &cfg, path, &client, 2, &tx, t0),
            Some(RemoteActionKind::ShutdownCountdown(5))
        );
        assert!(
            power
                .advance_shutdown(t0 + Duration::from_secs(2))
                .is_none()
        );
        assert!(power.cancel_shutdown(path, Some(&client), 2));
        assert!(!power.cancel_shutdown(path, Some(&client), 2));
        assert!(power.deadline().is_none());
        assert!(
            power
                .advance_shutdown(t0 + Duration::from_secs(10))
                .is_none()
        );
        // After cancelling, a new shutdown request can start immediately.
        assert_eq!(
            power.start(
                &shutdown_msg(id + 2),
                &cfg,
                path,
                &client,
                2,
                &tx,
                t0 + Duration::from_secs(2)
            ),
            Some(RemoteActionKind::ShutdownCountdown(5))
        );
    }
}
