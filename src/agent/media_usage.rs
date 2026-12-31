use super::{RETAINED, apply_category, mqtt_device, mqtt_origin};
use crate::{
    audio::Capture,
    mqtt_config::{Config, Entity},
};
use anyhow::Result;
use rumqttc::Client;
use serde_json::{Value, json};

pub(super) struct Sensor {
    pub entity: Entity,
    id: &'static str,
    name: &'static str,
    icon: &'static str,
    state_topic: String,
}

impl Sensor {
    pub fn new(base: &str) -> [Self; 2] {
        [
            (
                Entity::MicrophoneUse,
                "microphone_use",
                "Microphone use",
                "mdi:microphone",
            ),
            (Entity::CameraUse, "camera_use", "Camera use", "mdi:video"),
        ]
        .map(|(entity, id, name, icon)| Self {
            entity,
            id,
            name,
            icon,
            state_topic: format!("{base}/{id}/state"),
        })
    }

    fn config(&self, cfg: &Config, unique_id: &str, availability: &str) -> Value {
        let mut config = json!({
            "name": self.name,
            "icon": self.icon,
            "unique_id": unique_id,
            "default_entity_id": format!("binary_sensor.{}_{}", cfg.node, self.id),
            "device": mqtt_device(cfg),
            "origin": mqtt_origin(),
            "state_topic": self.state_topic,
            "value_template": "{{ 'None' if value_json.in_use is none else ('ON' if value_json.in_use else 'OFF') }}",
            "json_attributes_topic": self.state_topic,
            "json_attributes_template": "{{ {'apps': value_json.apps, 'attribution_complete': value_json.attribution_complete} | to_json }}",
            "availability": [
                {"topic": availability},
                {"topic": self.state_topic, "value_template": "{{ 'offline' if value_json.in_use is none else 'online' }}"},
            ],
            "availability_mode": "all",
            "qos": 1,
        });
        apply_category(&mut config, self.entity.ha_category());
        config
    }

    pub fn discover(&self, client: &Client, cfg: &Config, availability: &str) -> Result<()> {
        let unique_id = format!("hexa_agent_{}_{}", cfg.node, self.id);
        let enabled = cfg.exposes(self.entity);
        client.try_publish(
            format!("homeassistant/binary_sensor/{unique_id}/config"),
            if enabled {
                self.config(cfg, &unique_id, availability).to_string()
            } else {
                String::new()
            },
            RETAINED,
        )?;
        if !enabled {
            client.try_publish(&self.state_topic, "", RETAINED)?;
        }
        Ok(())
    }

    pub fn publish(&self, client: &Client, capture: &Capture) -> Result<()> {
        client.try_publish(&self.state_topic, payload(capture).to_string(), RETAINED)?;
        Ok(())
    }
}

fn payload(capture: &Capture) -> Value {
    json!({
        "in_use": capture.in_use(),
        "apps": capture.clients.iter().flatten().collect::<Vec<_>>(),
        "attribution_complete": capture.complete && !capture.clients.contains(&None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishes_the_apps_and_distinguishes_idle_unknown_and_unidentified_capture() {
        let mut capture = Capture::default();
        assert_eq!(
            payload(&capture),
            json!({"in_use": null, "apps": [], "attribution_complete": false})
        );
        capture.complete = true;
        assert_eq!(
            payload(&capture),
            json!({"in_use": false, "apps": [], "attribution_complete": true})
        );
        capture
            .clients
            .extend([Some("Photo Booth".into()), Some("Zoom".into()), None]);
        assert_eq!(
            payload(&capture),
            json!({"in_use": true, "apps": ["Photo Booth", "Zoom"], "attribution_complete": false})
        );
    }
}
