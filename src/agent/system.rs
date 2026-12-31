use super::{
    Message, Q, RETAINED, apply_category, metrics::MetricsSample, mqtt_device, mqtt_origin,
    session_os,
};
use crate::mqtt_config::{Config, Entity};
use anyhow::{Context, Result};
use rumqttc::{Client, PublishOptions};
use serde_json::{Map, Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CHIP_TEMPERATURE_NAME: &str = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    "Chip die temperature"
} else {
    "Chipset temperature"
};

const SESSION_POLL_INTERVAL: Duration = Duration::from_secs(5);

const METRICS: [(Entity, &str, &str, &str, Option<&str>); 8] = [
    (Entity::CpuUsage, "cpu_usage", "CPU usage", "%", None),
    (
        Entity::CpuTemperature,
        "cpu_temperature",
        "CPU temperature",
        "°C",
        Some("temperature"),
    ),
    (Entity::GpuUsage, "gpu_usage", "GPU usage", "%", None),
    (
        Entity::GpuTemperature,
        "gpu_temperature",
        "GPU temperature",
        "°C",
        Some("temperature"),
    ),
    (Entity::RamUsage, "ram_usage", "RAM usage", "%", None),
    (
        Entity::DiskUsage,
        "disk_usage",
        "System disk usage",
        "%",
        None,
    ),
    (Entity::Battery, "battery", "Battery", "%", Some("battery")),
    (
        Entity::ChipTemperature,
        "chip_temperature",
        CHIP_TEMPERATURE_NAME,
        "°C",
        Some("temperature"),
    ),
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SessionSnapshot {
    locked: Option<bool>,
    idle_minutes: Option<u64>,
    last_active: Option<String>,
}

pub(super) struct System {
    state_topic: String,
    event_topic: String,
    session_state_topic: String,
    marker: PathBuf,
    session: Option<String>,
    login_pending: bool,
    worker: Option<mpsc::SyncSender<()>>,
    sample_at: Option<Instant>,
    login_at: Option<Instant>,
    session_poll_at: Option<Instant>,
    idle_publish_at: Option<Instant>,
    sample: Option<(Instant, MetricsSample)>,
    published: bool,
    support: [bool; 8],
    ac_power_supported: bool,
    charging_supported: bool,
    lid_supported: bool,
    interval: Duration,
    locked: Option<bool>,
    idle_tracker: session_os::IdleTracker,
    idle_sample: Option<(u64, String)>,
    pending_lock_event: Option<&'static str>,
    last_session_snapshot: Option<SessionSnapshot>,
}

impl System {
    pub(super) fn new(base: &str, path: &Path) -> Self {
        let marker = path.with_file_name("desktop-session");
        let session = session_os::session_id();
        let login_pending = session
            .as_ref()
            .is_some_and(|id| fs::read_to_string(&marker).ok().as_ref() != Some(id));
        Self {
            state_topic: format!("{base}/system/state"),
            event_topic: format!("{base}/system/event"),
            session_state_topic: format!("{base}/session/state"),
            marker,
            session,
            login_pending,
            worker: None,
            sample_at: None,
            login_at: None,
            session_poll_at: None,
            idle_publish_at: None,
            sample: None,
            published: false,
            support: [false; 8],
            ac_power_supported: false,
            charging_supported: false,
            lid_supported: false,
            interval: Duration::from_secs(Config::DEFAULT_METRIC_INTERVAL_SECS.into()),
            locked: None,
            idle_tracker: session_os::IdleTracker::default(),
            idle_sample: None,
            pending_lock_event: None,
            last_session_snapshot: None,
        }
    }

    pub(super) fn deadline(&self, discovering: bool) -> Option<Instant> {
        self.sample_at
            .into_iter()
            .chain(self.login_at.filter(|_| !discovering))
            .chain(self.session_poll_at.filter(|_| !discovering))
            .min()
    }

    pub(super) fn stop(&mut self) {
        self.worker = None;
        self.sample_at = None;
        self.login_at = None;
        self.session_poll_at = None;
        self.idle_publish_at = None;
        self.sample = None;
        self.published = false;
        self.idle_sample = None;
        self.pending_lock_event = None;
        self.last_session_snapshot = None;
    }

    pub(super) fn observe_lock(&mut self, locked: bool) {
        if self.locked != Some(locked) {
            self.locked = Some(locked);
            self.pending_lock_event = Some(if locked { "lock" } else { "unlock" });
        }
    }

    pub(super) fn is_locked(&self) -> bool {
        self.locked == Some(true)
    }

    pub(super) fn poll_session(
        &mut self,
        report_session: bool,
        report_idle: bool,
        interval_secs: u32,
        now: Instant,
        wall: SystemTime,
    ) {
        if !report_session && !report_idle {
            self.session_poll_at = None;
            self.idle_publish_at = None;
            return;
        }
        let due = self.session_poll_at.is_none_or(|at| now >= at);
        if !due {
            return;
        }
        if report_session && let Some(locked) = session_os::is_locked() {
            if self.locked.is_some() && self.locked != Some(locked) {
                self.pending_lock_event = Some(if locked { "lock" } else { "unlock" });
            }
            self.locked = Some(locked);
        }
        if report_idle && let Some(idle) = session_os::idle_seconds() {
            let now_unix = wall
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let (idle_secs, last_active_unix, became_active) =
                self.idle_tracker.observe(now_unix, idle);
            self.idle_sample = Some((idle_secs, session_os::format_utc_rfc3339(last_active_unix)));
            if became_active {
                self.idle_publish_at = Some(now);
            }
        }
        self.session_poll_at = Some(now + SESSION_POLL_INTERVAL);
        if report_idle && self.idle_publish_at.is_none() {
            self.idle_publish_at = Some(now);
        } else if !report_idle {
            self.idle_publish_at = None;
        }
        let _ = interval_secs;
    }

    pub(super) fn publish_session(
        &mut self,
        client: &Client,
        cfg: &Config,
        now: Instant,
    ) -> Result<()> {
        let report_session = cfg.exposes(Entity::Session);
        let report_idle = cfg.exposes(Entity::UserIdle);
        if !report_session && !report_idle {
            return Ok(());
        }
        if report_session && let Some(event) = self.pending_lock_event {
            self.event(client, event)?;
            self.pending_lock_event = None;
        }
        let snapshot = self.session_snapshot(report_session, report_idle);
        let lock_changed = self
            .last_session_snapshot
            .as_ref()
            .is_none_or(|prev| prev.locked != snapshot.locked);
        let idle_due = report_idle && self.idle_publish_at.is_some_and(|at| now >= at);
        if !lock_changed && !idle_due {
            return Ok(());
        }
        if self.last_session_snapshot.as_ref() != Some(&snapshot) {
            client.try_publish(
                &self.session_state_topic,
                Self::session_payload(&snapshot),
                RETAINED,
            )?;
            self.last_session_snapshot = Some(snapshot);
        }
        if idle_due {
            self.idle_publish_at = Some(now + Duration::from_secs(cfg.metric_interval_secs.into()));
        }
        Ok(())
    }

    fn session_snapshot(&self, report_session: bool, report_idle: bool) -> SessionSnapshot {
        let locked = report_session.then_some(self.locked).flatten();
        let (idle_minutes, last_active) = if report_idle {
            match &self.idle_sample {
                Some((secs, ts)) => (Some(*secs / 60), Some(ts.clone())),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        SessionSnapshot {
            locked,
            idle_minutes,
            last_active,
        }
    }

    fn session_payload(snapshot: &SessionSnapshot) -> String {
        json!({
            "locked": snapshot.locked,
            "idle_minutes": snapshot.idle_minutes,
            "last_active": snapshot.last_active,
        })
        .to_string()
    }

    pub(super) fn sample_when(
        &mut self,
        on: bool,
        interval_secs: u32,
        now: Instant,
        tx: &mpsc::Sender<Message>,
    ) {
        let interval = Duration::from_secs(interval_secs.into());
        if !on {
            self.sample_at = None;
            self.sample = None;
            self.interval = interval;
            return;
        }
        if self.interval != interval {
            self.interval = interval;
            self.sample_at = None;
            self.sample = None;
        }
        if self.sample_at.is_some_and(|deadline| deadline > now) {
            return;
        }
        let worker = self.worker.get_or_insert_with(|| {
            let (trigger, rx) = mpsc::sync_channel(1);
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut metrics = super::metrics::Metrics::default();
                while rx.recv().is_ok() {
                    if tx.send(Message::Metrics(metrics.read())).is_err() {
                        break;
                    }
                }
            });
            trigger
        });
        let _ = worker.try_send(());
        self.sample_at = Some(now + interval);
    }

    pub(super) fn receive(&mut self, sample: MetricsSample) -> bool {
        let support = std::array::from_fn(|i| sample.values[i].is_some() || self.support[i]);
        let ac_power_supported = self.ac_power_supported || sample.ac_power.is_some();
        let charging_supported = self.charging_supported || sample.battery_charging.is_some();
        let lid_supported = self.lid_supported || sample.lid_open.is_some();
        let changed = support != self.support
            || ac_power_supported != self.ac_power_supported
            || charging_supported != self.charging_supported
            || lid_supported != self.lid_supported;
        self.support = support;
        self.ac_power_supported = ac_power_supported;
        self.charging_supported = charging_supported;
        self.lid_supported = lid_supported;
        self.sample = Some((Instant::now(), sample));
        self.published = false;
        changed
    }

    fn metric_discovery_messages(&self, cfg: &Config, available: &str) -> Vec<(String, String)> {
        let node = &cfg.node;
        let device = mqtt_device(cfg);
        let origin = mqtt_origin();
        METRICS
            .iter()
            .enumerate()
            .map(|(i, (entity, key, name, unit, class))| {
                let enabled = cfg.exposes(*entity)
                    && (!matches!(*entity, Entity::Battery | Entity::ChipTemperature)
                        || self.support[i]);
                let payload = if enabled {
                    let mut payload = json!({
                        "device": device,
                        "origin": origin,
                        "name": name,
                        "unique_id": format!("hexa_agent_{node}_{key}"),
                        "default_entity_id": format!("sensor.{node}_{key}"),
                        "state_topic": self.state_topic,
                        "value_template": format!("{{{{ value_json.{key} | default(none) }}}}"),
                        "unit_of_measurement": unit,
                        "state_class": "measurement",
                        "expire_after": cfg.metric_interval_secs * 3,
                        "availability_topic": available,
                    });
                    apply_category(&mut payload, entity.ha_category());
                    if let Some(class) = class {
                        payload["device_class"] = json!(class);
                    }
                    if *entity == Entity::DiskUsage {
                        payload["json_attributes_topic"] = json!(self.state_topic);
                        payload["json_attributes_template"] =
                            json!("{{ {'drives': value_json.drives | default({})} | to_json }}");
                    }
                    payload.to_string()
                } else {
                    String::new()
                };
                (
                    format!("homeassistant/sensor/hexa_agent_{node}_{key}/config"),
                    payload,
                )
            })
            .collect()
    }

    fn idle_discovery_messages(&self, cfg: &Config, available: &str) -> Vec<(String, String)> {
        let node = &cfg.node;
        let device = mqtt_device(cfg);
        let origin = mqtt_origin();
        let idle_enabled = cfg.exposes(Entity::UserIdle);
        [
            (
                "idle_time",
                "User idle time",
                "mdi:timer-sand",
                "idle_minutes",
                "duration",
                Some("min"),
                Some("measurement"),
            ),
            (
                "last_active",
                "Last active",
                "mdi:clock-outline",
                "last_active",
                "timestamp",
                None,
                None,
            ),
        ]
        .into_iter()
        .map(|(key, name, icon, field, device_class, unit, state_class)| {
            let payload = if idle_enabled {
                let mut payload = json!({
                    "device": device,
                    "origin": origin,
                    "name": name,
                    "icon": icon,
                    "unique_id": format!("hexa_agent_{node}_{key}"),
                    "default_entity_id": format!("sensor.{node}_{key}"),
                    "state_topic": self.session_state_topic,
                    "value_template": format!("{{{{ value_json.{field} | default(none) }}}}"),
                    "device_class": device_class,
                    "availability": [
                        {"topic": available},
                        {
                            "topic": self.session_state_topic,
                            "value_template": format!("{{{{ 'online' if value_json.{field} is not none else 'offline' }}}}"),
                        }
                    ],
                    "availability_mode": "all",
                    "qos": 1,
                });
                if let Some(unit) = unit {
                    payload["unit_of_measurement"] = json!(unit);
                }
                if let Some(state_class) = state_class {
                    payload["state_class"] = json!(state_class);
                }
                apply_category(&mut payload, Entity::UserIdle.ha_category());
                payload.to_string()
            } else {
                String::new()
            };
            (
                format!("homeassistant/sensor/hexa_agent_{node}_{key}/config"),
                payload,
            )
        })
        .collect()
    }

    pub(super) fn discover(
        &mut self,
        client: &Client,
        cfg: &Config,
        available: &str,
    ) -> Result<()> {
        let node = &cfg.node;
        let device = mqtt_device(cfg);
        let origin = mqtt_origin();
        for (topic, payload) in self.metric_discovery_messages(cfg, available) {
            client.try_publish(topic, payload, RETAINED)?;
        }
        for (entity_kind, enabled, key, name, device_class, icon) in [
            (
                Entity::AcPower,
                cfg.exposes(Entity::AcPower) && self.ac_power_supported,
                "ac_power",
                "AC power",
                "plug",
                None,
            ),
            (
                Entity::AcPower,
                cfg.exposes(Entity::AcPower) && self.charging_supported,
                "battery_charging",
                "Battery charging",
                "battery_charging",
                None,
            ),
            (
                Entity::LidState,
                cfg.exposes(Entity::LidState) && self.lid_supported,
                "lid_open",
                "Laptop lid",
                "opening",
                Some("mdi:laptop"),
            ),
        ] {
            let entity_key = if key == "lid_open" { "lid" } else { key };
            let payload = if enabled {
                let mut payload = json!({
                    "device": device,
                    "origin": origin,
                    "name": name,
                    "unique_id": format!("hexa_agent_{node}_{entity_key}"),
                    "default_entity_id": format!("binary_sensor.{node}_{entity_key}"),
                    "state_topic": self.state_topic,
                    "value_template": format!("{{{{ 'None' if value_json.{key} is none else ('ON' if value_json.{key} else 'OFF') }}}}"),
                    "device_class": device_class,
                    "expire_after": cfg.metric_interval_secs * 3,
                    "availability_topic": available,
                });
                apply_category(&mut payload, entity_kind.ha_category());
                if let Some(icon) = icon {
                    payload["icon"] = json!(icon);
                }
                payload.to_string()
            } else {
                String::new()
            };
            client.try_publish(
                format!("homeassistant/binary_sensor/hexa_agent_{node}_{entity_key}/config"),
                payload,
                RETAINED,
            )?;
        }
        let session_enabled = cfg.exposes(Entity::Session);
        client.try_publish(
            format!("homeassistant/event/hexa_agent_{node}_session/config"),
            if session_enabled {
                let mut payload = json!({
                    "device": device,
                    "origin": origin,
                    "name": "Desktop session",
                    "unique_id": format!("hexa_agent_{node}_session"),
                    "default_entity_id": format!("event.{node}_desktop_session"),
                    "state_topic": self.event_topic,
                    "event_types": ["login", "logout", "session_end", "lock", "unlock"],
                    "availability_topic": available,
                    "qos": 1,
                });
                apply_category(&mut payload, Entity::Session.ha_category());
                payload.to_string()
            } else {
                String::new()
            },
            RETAINED,
        )?;
        let session_availability = |field: &str| {
            json!([
                {"topic": available},
                {
                    "topic": self.session_state_topic,
                    "value_template": format!("{{{{ 'online' if value_json.{field} is not none else 'offline' }}}}"),
                }
            ])
        };
        client.try_publish(
            format!("homeassistant/binary_sensor/hexa_agent_{node}_session_locked/config"),
            if session_enabled {
                let mut payload = json!({
                    "device": device,
                    "origin": origin,
                    "name": "Session locked",
                    "icon": "mdi:lock",
                    "unique_id": format!("hexa_agent_{node}_session_locked"),
                    "default_entity_id": format!("binary_sensor.{node}_session_locked"),
                    "state_topic": self.session_state_topic,
                    "value_template": "{{ 'None' if value_json.locked is none else ('ON' if value_json.locked else 'OFF') }}",
                    "availability": session_availability("locked"),
                    "availability_mode": "all",
                    "qos": 1,
                });
                apply_category(&mut payload, Entity::Session.ha_category());
                payload.to_string()
            } else {
                String::new()
            },
            RETAINED,
        )?;
        let idle_enabled = cfg.exposes(Entity::UserIdle);
        for (topic, payload) in self.idle_discovery_messages(cfg, available) {
            client.try_publish(topic, payload, RETAINED)?;
        }
        self.published = false;
        self.last_session_snapshot = None;
        if !cfg.exposes_metrics() {
            client.try_publish(&self.state_topic, "", RETAINED)?;
        }
        if !session_enabled && !idle_enabled {
            client.try_publish(&self.session_state_topic, "", RETAINED)?;
        }
        Ok(())
    }

    pub(super) fn schedule_login(&mut self, ready: bool, now: Instant) {
        if !ready {
            self.login_at = None;
        } else if self.login_pending && self.login_at.is_none() {
            // Give Home Assistant time to subscribe after discovery.
            self.login_at = Some(now + Duration::from_secs(2));
        }
    }

    pub(super) fn publish_metrics(&mut self, client: &Client, cfg: &Config) -> Result<()> {
        let Some((sampled_at, sample)) = self.sample.as_ref() else {
            return Ok(());
        };
        if self.published || sampled_at.elapsed() >= self.interval * 2 {
            return Ok(());
        }
        let payload = self.metrics_payload(sample, cfg);
        client.try_publish(&self.state_topic, payload, PublishOptions::new(Q))?;
        self.published = true;
        Ok(())
    }

    fn metrics_payload(&self, sample: &MetricsSample, cfg: &Config) -> String {
        // Send a reading per sample, including unchanged values, to refresh expire_after.
        let mut fields: Map<String, Value> = METRICS
            .iter()
            .zip(sample.values)
            .map(|((entity, key, _, _, _), value)| {
                let value = cfg
                    .exposes(*entity)
                    .then_some(value)
                    .flatten()
                    .map(|value| (value * 10.0).round() / 10.0);
                ((*key).into(), json!(value))
            })
            .collect();
        if cfg.exposes(Entity::DiskUsage) {
            let drives: Map<String, Value> = sample
                .disks
                .iter()
                .map(|(mount, disk)| {
                    (
                        mount.clone(),
                        json!({
                            "usage_percent": disk.usage_percent,
                            "used_gb": disk.used_gb,
                            "free_gb": disk.free_gb,
                            "total_gb": disk.total_gb,
                        }),
                    )
                })
                .collect();
            fields.insert("drives".into(), Value::Object(drives));
        }
        let ac_enabled = cfg.exposes(Entity::AcPower);
        fields.insert(
            "ac_power".into(),
            json!(ac_enabled.then_some(sample.ac_power).flatten()),
        );
        fields.insert(
            "battery_charging".into(),
            json!(ac_enabled.then_some(sample.battery_charging).flatten()),
        );
        fields.insert(
            "lid_open".into(),
            json!(
                cfg.exposes(Entity::LidState)
                    .then_some(sample.lid_open)
                    .flatten()
            ),
        );
        Value::Object(fields).to_string()
    }

    pub(super) fn login(&mut self, client: &Client, now: Instant) -> Result<()> {
        if !super::is_due(self.login_at, now) {
            return Ok(());
        }
        if let Some(id) = &self.session {
            self.login_at = Some(now + Duration::from_secs(2));
            let previous = match fs::read(&self.marker) {
                Ok(previous) => Some(previous),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error).context("Could not read desktop session marker"),
            };
            if previous.as_deref() != Some(id.as_bytes()) {
                // Once the broker can see an event, an immediate restart must
                // see the session marker too.
                crate::atomic_file::replace(&self.marker, id.as_bytes())
                    .context("Could not remember desktop session")?;
                if let Err(error) = self.event(client, "login") {
                    match previous {
                        Some(previous) => crate::atomic_file::replace(&self.marker, &previous),
                        None => fs::remove_file(&self.marker),
                    }
                    .context("Could not restore desktop session marker after MQTT queue failure")?;
                    return Err(error);
                }
            }
        }
        self.login_pending = false;
        self.login_at = None;
        Ok(())
    }

    pub(super) fn event(&self, client: &Client, event: &'static str) -> Result<()> {
        client.try_publish(
            &self.event_topic,
            json!({"event_type": event}).to_string(),
            PublishOptions::new(Q),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observe_lock_tracks_state_transitions_and_deduplicates() {
        let dir = std::env::temp_dir().join(format!("hexa-sys-test-{}", std::process::id()));
        let mut sys = System::new("hexa-agent/test", &dir.join("config.toml"));
        assert!(!sys.is_locked());
        assert_eq!(sys.pending_lock_event, None);

        sys.observe_lock(true);
        assert!(sys.is_locked());
        assert_eq!(sys.pending_lock_event, Some("lock"));

        // Repeated identical state must not re-queue a duplicate event.
        sys.pending_lock_event = None;
        sys.observe_lock(true);
        assert_eq!(sys.pending_lock_event, None);

        sys.observe_lock(false);
        assert!(!sys.is_locked());
        assert_eq!(sys.pending_lock_event, Some("unlock"));
    }

    #[test]
    fn receive_updates_sensor_support_flags_and_marks_unpublished() {
        let dir = std::env::temp_dir().join(format!("hexa-sys-rec-{}", std::process::id()));
        let mut sys = System::new("hexa-agent/test", &dir.join("config.toml"));
        let mut sample = MetricsSample {
            values: [None; 8],
            disks: std::collections::BTreeMap::new(),
            ac_power: Some(true),
            battery_charging: Some(false),
            lid_open: Some(true),
        };
        sample.values[0] = Some(42.56);
        let rediscover = sys.receive(sample.clone());
        assert!(rediscover);
        assert!(sys.support[0]);
        assert!(!sys.support[1]);
        assert!(!sys.support[7]);
        assert!(sys.ac_power_supported);
        assert!(sys.charging_supported);
        assert!(sys.lid_supported);
        assert!(!sys.published);

        // Receiving again with the same supported sensors must not trigger rediscovery.
        sys.published = true;
        assert!(!sys.receive(sample));
        assert!(!sys.published);
    }

    #[test]
    fn metrics_payload_includes_all_drives_and_chip_temp_support_tracks_readings() {
        let dir = std::env::temp_dir().join(format!("hexa-sys-drives-{}", std::process::id()));
        let mut sys = System::new("hexa-agent/test", &dir.join("config.toml"));
        let mut cfg = Config {
            node: "pc".into(),
            ..Config::default()
        };
        cfg.entities.insert(Entity::DiskUsage, true);
        cfg.entities.insert(Entity::ChipTemperature, true);

        let mut disks = std::collections::BTreeMap::new();
        disks.insert(
            "C:".into(),
            super::super::metrics::DiskMetrics {
                usage_percent: 61.5,
                used_gb: 307.5,
                free_gb: 192.5,
                total_gb: 500.0,
            },
        );
        disks.insert(
            "D:".into(),
            super::super::metrics::DiskMetrics {
                usage_percent: 25.0,
                used_gb: 250.0,
                free_gb: 750.0,
                total_gb: 1000.0,
            },
        );
        let mut sample = MetricsSample {
            values: [None; 8],
            disks,
            ..MetricsSample::default()
        };
        sample.values[5] = Some(61.5);

        // No chipset temp reading -> support[7] stays false and chip_temperature discovery is cleared.
        assert!(sys.receive(sample.clone()));
        assert!(!sys.support[7]);
        let discovery: std::collections::HashMap<_, _> = sys
            .metric_discovery_messages(&cfg, "hexa-agent/test/availability")
            .into_iter()
            .collect();
        assert!(discovery["homeassistant/sensor/hexa_agent_pc_chip_temperature/config"].is_empty());
        let disk_disc: Value = serde_json::from_str(
            &discovery["homeassistant/sensor/hexa_agent_pc_disk_usage/config"],
        )
        .unwrap();
        assert_eq!(
            disk_disc["json_attributes_topic"],
            "hexa-agent/test/system/state"
        );
        assert_eq!(
            disk_disc["json_attributes_template"],
            "{{ {'drives': value_json.drives | default({})} | to_json }}"
        );

        let payload: Value = serde_json::from_str(&sys.metrics_payload(&sample, &cfg)).unwrap();
        assert_eq!(payload["disk_usage"], 61.5);
        assert_eq!(payload["drives"]["C:"]["usage_percent"], 61.5);
        assert_eq!(payload["drives"]["D:"]["usage_percent"], 25.0);
        assert_eq!(payload["drives"]["D:"]["free_gb"], 750.0);

        // Once chipset temp publishes a reading, support[7] flips true and discovery exposes it.
        sample.values[7] = Some(48.2);
        assert!(sys.receive(sample));
        assert!(sys.support[7]);
        let discovery: std::collections::HashMap<_, _> = sys
            .metric_discovery_messages(&cfg, "hexa-agent/test/availability")
            .into_iter()
            .collect();
        assert!(
            !discovery["homeassistant/sensor/hexa_agent_pc_chip_temperature/config"].is_empty()
        );
    }

    #[test]
    fn idle_time_uses_minutes_in_discovery_and_session_payload() {
        let dir = std::env::temp_dir().join(format!("hexa-sys-idle-{}", std::process::id()));
        let mut sys = System::new("hexa-agent/test", &dir.join("config.toml"));
        let mut cfg = Config {
            node: "pc".into(),
            ..Config::default()
        };
        cfg.entities.insert(Entity::UserIdle, true);

        let discovery: std::collections::HashMap<_, _> = sys
            .idle_discovery_messages(&cfg, "hexa-agent/test/availability")
            .into_iter()
            .collect();
        let idle_disc: Value =
            serde_json::from_str(&discovery["homeassistant/sensor/hexa_agent_pc_idle_time/config"])
                .unwrap();
        assert_eq!(idle_disc["unit_of_measurement"], "min");
        assert_eq!(idle_disc["device_class"], "duration");
        assert_eq!(
            idle_disc["value_template"],
            "{{ value_json.idle_minutes | default(none) }}"
        );
        assert_eq!(
            idle_disc["availability"][1]["value_template"],
            "{{ 'online' if value_json.idle_minutes is not none else 'offline' }}"
        );

        sys.idle_sample = Some((59, "2026-01-01T00:00:00Z".into()));
        let payload: Value =
            serde_json::from_str(&System::session_payload(&sys.session_snapshot(false, true)))
                .unwrap();
        assert_eq!(payload["idle_minutes"], 0);

        sys.idle_sample = Some((125, "2026-01-01T00:00:00Z".into()));
        let payload: Value =
            serde_json::from_str(&System::session_payload(&sys.session_snapshot(false, true)))
                .unwrap();
        assert_eq!(payload["idle_minutes"], 2);
    }
}
