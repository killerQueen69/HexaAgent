//! Home Assistant MQTT discovery, state publishing, and command routing for external plugins.
use super::{RETAINED, mqtt_device, mqtt_origin};
use crate::{
    logging::log,
    mqtt_config::Config,
    plugins::protocol::{HaEntityKind, HaEntitySpec, PluginId},
};
use anyhow::Result;
use rumqttc::{Client, Publish};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub(super) const MAX_COMMAND_PAYLOAD_BYTES: usize = 256;
pub const PLUGIN_ENABLED_ENTITY_ID: &str = "plugin_enabled";

#[derive(Clone, Debug, PartialEq, Eq)]
struct LifecycleEntry {
    name: String,
    enabled: bool,
    expose: bool,
}

#[derive(Clone, Debug)]
struct RegisteredEntity {
    spec: HaEntitySpec,
    state: Option<String>,
}

pub(super) struct PluginMqtt {
    base: String,
    pub(super) command_wildcard: String,
    pub(super) subscribed: bool,
    plugins: BTreeMap<PluginId, BTreeMap<String, RegisteredEntity>>,
    /// Host-managed enable/disable switches for installed HA-capable plugins.
    lifecycle: BTreeMap<PluginId, LifecycleEntry>,
    /// Tracks `(component, plugin_id, entity_id)` currently published to HA discovery.
    discovered: BTreeSet<(&'static str, PluginId, String)>,
}

impl PluginMqtt {
    pub(super) fn new(base: &str) -> Self {
        Self {
            base: base.to_owned(),
            command_wildcard: format!("{base}/plugin/+/+/set"),
            subscribed: false,
            plugins: BTreeMap::new(),
            lifecycle: BTreeMap::new(),
            discovered: BTreeSet::new(),
        }
    }

    pub(super) fn sync_lifecycle(
        &mut self,
        plugins: Vec<(PluginId, String, bool, bool)>,
        client: Option<&Client>,
        cfg: &Config,
        availability: &str,
        log_path: &Path,
    ) {
        let next: BTreeMap<PluginId, LifecycleEntry> = plugins
            .into_iter()
            .map(|(id, name, enabled, expose)| {
                (
                    id,
                    LifecycleEntry {
                        name,
                        enabled,
                        expose,
                    },
                )
            })
            .collect();
        if next == self.lifecycle {
            return;
        }
        self.lifecycle = next;
        if let Some(client) = client
            && let Err(err) = self.discover(client, cfg, availability)
        {
            log(
                log_path,
                &format!("Plugin HA lifecycle discovery publish failed: {err:#}"),
            );
        }
    }

    pub(super) fn register(
        &mut self,
        plugin_id: PluginId,
        entities: Vec<HaEntitySpec>,
        client: Option<&Client>,
        cfg: &Config,
        availability: &str,
        log_path: &Path,
    ) {
        let mut map = BTreeMap::new();
        for spec in entities {
            if !valid_entity_id(&spec.id) || spec.id == PLUGIN_ENABLED_ENTITY_ID {
                log(
                    log_path,
                    &format!(
                        "plugin[{plugin_id}] skipped invalid or reserved HA entity id '{}'",
                        spec.id
                    ),
                );
                continue;
            }
            let state = spec
                .state
                .as_deref()
                .map(|s| normalize_entity_state(spec.kind, s));
            map.insert(spec.id.clone(), RegisteredEntity { spec, state });
        }
        if map.is_empty() {
            self.plugins.remove(&plugin_id);
        } else {
            self.plugins.insert(plugin_id, map);
        }
        if let Some(client) = client
            && let Err(err) = self.discover(client, cfg, availability)
        {
            log(
                log_path,
                &format!("Plugin HA discovery publish failed: {err:#}"),
            );
        }
    }

    pub(super) fn update_state(
        &mut self,
        plugin_id: &PluginId,
        entity_id: &str,
        state: String,
        client: Option<&Client>,
        log_path: &Path,
    ) {
        let Some(entry) = self
            .plugins
            .get_mut(plugin_id)
            .and_then(|m| m.get_mut(entity_id))
        else {
            return;
        };
        let state = normalize_entity_state(entry.spec.kind, &state);
        entry.state = Some(state.clone());
        if let Some(client) = client {
            let topic = self.state_topic(plugin_id, entity_id);
            if let Err(err) = client.try_publish(topic, state, RETAINED) {
                log(
                    log_path,
                    &format!("Plugin HA state publish failed: {err:#}"),
                );
            }
        }
    }

    pub(super) fn remove_plugin(
        &mut self,
        plugin_id: &PluginId,
        client: Option<&Client>,
        cfg: &Config,
        availability: &str,
        log_path: &Path,
    ) {
        if self.plugins.remove(plugin_id).is_some()
            && let Some(client) = client
            && let Err(err) = self.discover(client, cfg, availability)
        {
            log(log_path, &format!("Plugin HA cleanup failed: {err:#}"));
        }
    }

    pub(super) fn discover(
        &mut self,
        client: &Client,
        cfg: &Config,
        availability: &str,
    ) -> Result<()> {
        let node = &cfg.node;
        let device = mqtt_device(cfg);
        let origin = mqtt_origin();
        let mut current = BTreeSet::new();

        for (plugin_id, entities) in &self.plugins {
            for (entity_id, entry) in entities {
                let comp = component_name(entry.spec.kind);
                let needs_cmd =
                    matches!(entry.spec.kind, HaEntityKind::Switch | HaEntityKind::Button);
                if needs_cmd && !self.subscribed {
                    continue;
                }
                let key = (comp, plugin_id.clone(), entity_id.clone());
                current.insert(key);

                let unique_id = format!("hexa_agent_{node}_plugin_{plugin_id}_{entity_id}");
                let state_topic = self.state_topic(plugin_id, entity_id);
                let command_topic = self.command_topic(plugin_id, entity_id);
                let mut config = json!({
                    "name": entry.spec.name.trim(),
                    "device": device,
                    "origin": origin,
                    "unique_id": unique_id,
                    "default_entity_id": format!("{comp}.{node}_{plugin_id}_{entity_id}"),
                    "availability_topic": availability,
                });
                if let Some(icon) = entry.spec.icon.as_deref().filter(|s| !s.is_empty()) {
                    config["icon"] = json!(icon);
                }
                match entry.spec.kind {
                    HaEntityKind::Switch => {
                        config["state_topic"] = json!(state_topic);
                        config["command_topic"] = json!(command_topic);
                        config["payload_on"] = json!("ON");
                        config["payload_off"] = json!("OFF");
                        config["state_on"] = json!("on");
                        config["state_off"] = json!("off");
                        config["qos"] = json!(0);
                    }
                    HaEntityKind::Button => {
                        config["command_topic"] = json!(command_topic);
                        config["payload_press"] = json!("PRESS");
                        config["qos"] = json!(0);
                    }
                    HaEntityKind::Sensor => {
                        config["state_topic"] = json!(state_topic);
                    }
                }
                let disc_topic = format!(
                    "homeassistant/{comp}/hexa_agent_{node}_plugin_{plugin_id}_{entity_id}/config"
                );
                client.try_publish(disc_topic, config.to_string(), RETAINED)?;
                if let Some(state) = &entry.state
                    && matches!(entry.spec.kind, HaEntityKind::Switch | HaEntityKind::Sensor)
                {
                    client.try_publish(state_topic, state.clone(), RETAINED)?;
                }
            }
        }

        if self.subscribed {
            for (plugin_id, entry) in &self.lifecycle {
                let comp = component_name(HaEntityKind::Switch);
                let entity_id = PLUGIN_ENABLED_ENTITY_ID;
                let disc_topic = format!(
                    "homeassistant/{comp}/hexa_agent_{node}_plugin_{plugin_id}_{entity_id}/config"
                );
                if !entry.expose {
                    client.try_publish(disc_topic, String::new(), RETAINED)?;
                    self.discovered
                        .remove(&(comp, plugin_id.clone(), entity_id.to_owned()));
                    continue;
                }
                current.insert((comp, plugin_id.clone(), entity_id.to_owned()));

                let unique_id = format!("hexa_agent_{node}_plugin_{plugin_id}_{entity_id}");
                let state_topic = self.state_topic(plugin_id, entity_id);
                let command_topic = self.command_topic(plugin_id, entity_id);
                let label = if entry.name.trim().is_empty() {
                    format!("{plugin_id} Plugin")
                } else {
                    format!("{} Plugin", entry.name.trim())
                };
                let config = json!({
                    "name": label,
                    "device": device,
                    "origin": origin,
                    "unique_id": unique_id,
                    "default_entity_id": format!("{comp}.{node}_{plugin_id}_{entity_id}"),
                    "availability_topic": availability,
                    "icon": "mdi:puzzle",
                    "state_topic": state_topic,
                    "command_topic": command_topic,
                    "payload_on": "ON",
                    "payload_off": "OFF",
                    "state_on": "on",
                    "state_off": "off",
                    "qos": 0,
                });
                client.try_publish(disc_topic, config.to_string(), RETAINED)?;
                client.try_publish(
                    state_topic,
                    if entry.enabled { "on" } else { "off" },
                    RETAINED,
                )?;
            }
        }

        for old in self.discovered.difference(&current) {
            let (comp, plugin_id, entity_id) = old;
            let disc_topic = format!(
                "homeassistant/{comp}/hexa_agent_{node}_plugin_{plugin_id}_{entity_id}/config"
            );
            client.try_publish(disc_topic, String::new(), RETAINED)?;
        }
        self.discovered = current;
        Ok(())
    }

    pub(super) fn parse_command(&self, message: &Publish) -> Option<(PluginId, String, String)> {
        if !self.subscribed || message.retain || message.payload.len() > MAX_COMMAND_PAYLOAD_BYTES {
            return None;
        }
        let topic = std::str::from_utf8(&message.topic).ok()?;
        let prefix = format!("{}/plugin/", self.base);
        let rest = topic.strip_prefix(&prefix)?;
        let rest = rest.strip_suffix("/set")?;
        let (plugin_raw, entity_id) = rest.split_once('/')?;
        if entity_id.contains('/') {
            return None;
        }
        let plugin_id = PluginId::parse(plugin_raw).ok()?;
        let is_lifecycle = entity_id == PLUGIN_ENABLED_ENTITY_ID
            && self.lifecycle.get(&plugin_id).is_some_and(|e| e.expose);
        if !is_lifecycle {
            let entry = self.plugins.get(&plugin_id)?.get(entity_id)?;
            if !matches!(entry.spec.kind, HaEntityKind::Switch | HaEntityKind::Button) {
                return None;
            }
        }
        let payload = std::str::from_utf8(&message.payload)
            .ok()?
            .trim()
            .to_owned();
        Some((plugin_id, entity_id.to_owned(), payload))
    }

    fn state_topic(&self, plugin_id: &PluginId, entity_id: &str) -> String {
        format!("{}/plugin/{plugin_id}/{entity_id}/state", self.base)
    }

    fn command_topic(&self, plugin_id: &PluginId, entity_id: &str) -> String {
        format!("{}/plugin/{plugin_id}/{entity_id}/set", self.base)
    }
}

fn component_name(kind: HaEntityKind) -> &'static str {
    match kind {
        HaEntityKind::Switch => "switch",
        HaEntityKind::Button => "button",
        HaEntityKind::Sensor => "sensor",
    }
}

fn normalize_entity_state(kind: HaEntityKind, raw: &str) -> String {
    match kind {
        HaEntityKind::Switch => raw.trim().to_ascii_lowercase(),
        HaEntityKind::Button | HaEntityKind::Sensor => raw.to_owned(),
    }
}

fn valid_entity_id(raw: &str) -> bool {
    PluginId::parse(raw).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_registered_plugin_command_topic() {
        let mut mqtt = PluginMqtt::new("hexa/pc");
        mqtt.subscribed = true;
        let pid = PluginId::parse("localsend").unwrap();
        mqtt.plugins.insert(
            pid.clone(),
            BTreeMap::from([(
                "receive".into(),
                RegisteredEntity {
                    spec: HaEntitySpec {
                        id: "receive".into(),
                        kind: HaEntityKind::Switch,
                        name: "LocalSend Receive".into(),
                        icon: None,
                        state: Some("on".into()),
                    },
                    state: Some("on".into()),
                },
            )]),
        );
        let pub_msg = Publish::new(
            "hexa/pc/plugin/localsend/receive/set",
            rumqttc::QoS::AtMostOnce,
            "OFF",
        );
        assert_eq!(
            mqtt.parse_command(&pub_msg),
            Some((pid, "receive".into(), "OFF".into()))
        );
    }

    #[test]
    fn normalizes_switch_state_and_parses_plugin_enabled_command() {
        assert_eq!(normalize_entity_state(HaEntityKind::Switch, "ON"), "on");
        assert_eq!(normalize_entity_state(HaEntityKind::Switch, "OFF"), "off");
        assert_eq!(
            normalize_entity_state(HaEntityKind::Sensor, "Running (3 rules)"),
            "Running (3 rules)"
        );

        let mut mqtt = PluginMqtt::new("hexa/pc");
        mqtt.subscribed = true;
        let pid = PluginId::parse("hexaflow").unwrap();
        mqtt.lifecycle.insert(
            pid.clone(),
            LifecycleEntry {
                name: "HexaFlow".into(),
                enabled: false,
                expose: true,
            },
        );
        let pub_msg = Publish::new(
            "hexa/pc/plugin/hexaflow/plugin_enabled/set",
            rumqttc::QoS::AtMostOnce,
            "ON",
        );
        assert_eq!(
            mqtt.parse_command(&pub_msg),
            Some((pid.clone(), PLUGIN_ENABLED_ENTITY_ID.into(), "ON".into()))
        );
        mqtt.lifecycle.get_mut(&pid).unwrap().expose = false;
        assert_eq!(mqtt.parse_command(&pub_msg), None);
    }
}
