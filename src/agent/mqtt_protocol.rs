//! MQTT broker state, subscription lifecycle, topic naming, and HA discovery payloads.
use super::{MqttStatus, Q};
use crate::mqtt_config::{Config, Entity, EntityCategory};
use rumqttc::SubscribeReasonCode;
use serde_json::json;
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Subscriptions {
    Needed,
    Queued,
    Sent(u16),
    Active,
    Rejected,
}

impl Subscriptions {
    pub(super) fn acknowledge(
        self,
        packet: u16,
        codes: &[SubscribeReasonCode],
        expected: usize,
    ) -> Self {
        if self != Self::Sent(packet) {
            return self;
        }
        if codes.len() == expected
            && codes
                .iter()
                .all(|code| *code == SubscribeReasonCode::Success(Q))
        {
            Self::Active
        } else {
            Self::Rejected
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Broker {
    Offline(MqttStatus),
    Online(Subscriptions),
}

impl Broker {
    pub(super) fn online() -> Self {
        Self::Online(Subscriptions::Needed)
    }

    pub(super) fn subscriptions(self) -> Option<Subscriptions> {
        match self {
            Self::Offline(_) => None,
            Self::Online(subscriptions) => Some(subscriptions),
        }
    }

    pub(super) fn set_subscriptions(&mut self, value: Subscriptions) {
        if let Self::Online(subscriptions) = self {
            *subscriptions = value;
        }
    }

    pub(super) fn subscribed(self) -> bool {
        self.subscriptions() == Some(Subscriptions::Active)
    }

    pub(super) fn status(self) -> MqttStatus {
        match self {
            Self::Offline(status) => status,
            Self::Online(Subscriptions::Rejected) => MqttStatus::SubscriptionFailed,
            Self::Online(Subscriptions::Active) => MqttStatus::Connected,
            Self::Online(_) => MqttStatus::Connecting,
        }
    }
}

pub(super) struct MqttDeadlines {
    pub(super) subscribe: Instant,
    pub(super) discovery: Option<Instant>,
    pub(super) publish_state: Option<Instant>,
}

impl MqttDeadlines {
    pub(super) fn next(&self, broker: Broker) -> Option<Instant> {
        let subscription_deadline = match broker.subscriptions() {
            Some(Subscriptions::Needed | Subscriptions::Queued | Subscriptions::Sent(_)) => {
                Some(self.subscribe)
            }
            _ => None,
        };
        [
            subscription_deadline,
            self.discovery.filter(|_| broker.subscribed()),
            self.publish_state.filter(|_| broker.subscribed()),
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

pub(super) struct Topics {
    pub(super) base: String,
    pub(super) set: String,
    pub(super) state: String,
    pub(super) availability: String,
    pub(super) discovery: String,
}

impl Topics {
    pub(super) fn for_node(node: &str) -> Self {
        let base = format!("hexa-agent/{node}");
        Self {
            set: format!("{base}/set"),
            state: format!("{base}/state"),
            availability: format!("{base}/availability"),
            discovery: format!("homeassistant/switch/hexa_agent_{node}/config"),
            base,
        }
    }
}

pub(super) fn discovery_config(cfg: &Config, set: &str, state: &str, availability: &str) -> String {
    let node = &cfg.node;
    let mut config = json!({
        "name": "Microphone",
        "device": mqtt_device(cfg),
        "origin": mqtt_origin(),
        "unique_id": format!("hexa_agent_{node}"),
        "default_entity_id": format!("switch.{node}_microphone"),
        "command_topic": set,
        "state_topic": state,
        "availability": [
            {"topic": availability},
            {"topic": state, "value_template": "{{ 'online' if value in ['ON', 'OFF'] else 'offline' }}"},
        ],
        "availability_mode": "all",
        "payload_on": "ON",
        "payload_off": "OFF",
        "payload_available": "online",
        "payload_not_available": "offline",
        "optimistic": false,
        "retain": false,
        "qos": 1,
        "icon": "mdi:microphone",
    });
    apply_category(&mut config, Entity::Microphone.ha_category());
    config.to_string()
}

pub(super) fn mqtt_device(cfg: &Config) -> serde_json::Value {
    let node = cfg.node.as_str();
    let display = match node {
        "pc" => "PC",
        "mac" => "Mac",
        "linux" => "Linux",
        _ => node,
    };
    let model = if cfg!(target_os = "macos") {
        "HexaAgent (macOS)"
    } else if cfg!(windows) {
        "HexaAgent (Windows)"
    } else if cfg!(target_os = "linux") {
        "HexaAgent (Linux)"
    } else {
        "HexaAgent"
    };
    let mut device = json!({
        "identifiers": [format!("hexa_agent_{node}")],
        "name": format!("HexaAgent {display}"),
        "manufacturer": "Hexa Tech",
        "model": model,
        "sw_version": env!("CARGO_PKG_VERSION"),
    });
    let macs = cfg.native_wake_macs();
    if !macs.is_empty() {
        device["connections"] = json!(
            macs.iter()
                .map(|mac| ["mac", mac.as_str()])
                .collect::<Vec<_>>()
        );
    }
    device
}

pub(super) fn mqtt_origin() -> serde_json::Value {
    json!({
        "name": "HexaAgent",
        "sw_version": env!("CARGO_PKG_VERSION"),
    })
}

pub(super) fn apply_category(config: &mut serde_json::Value, category: Option<EntityCategory>) {
    if let Some(category) = category {
        config["entity_category"] = json!(category.as_str());
    }
}

pub(super) fn is_fresh_request_id(id: u64, last_id: u64, now: SystemTime) -> bool {
    const LIFETIME: Duration = Duration::from_secs(10);
    const CLOCK_LEEWAY: Duration = Duration::from_secs(2);

    if id <= last_id {
        return false;
    }
    let Some(issued) = std::time::UNIX_EPOCH.checked_add(Duration::from_micros(id)) else {
        return false;
    };
    now.duration_since(issued).unwrap_or_default() <= LIFETIME
        && issued.duration_since(now).unwrap_or_default() <= CLOCK_LEEWAY
}
