use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

// ponytail: process-wide config lock; serializes read-modify-write saves across UI and agent threads.
static CONFIG_SAVE_LOCK: Mutex<()> = Mutex::new(());

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct CustomCommand {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u32>,
}

impl CustomCommand {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            (1..=48).contains(&self.id.len())
                && self
                    .id
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_'),
            "Custom command id '{}' must contain 1–48 lowercase letters, digits, or underscores",
            self.id
        );
        let name = self.name.trim();
        anyhow::ensure!(
            !name.is_empty() && name.len() <= 64 && !name.chars().any(char::is_control),
            "Custom command '{}' must have a valid display name (1–64 chars)",
            self.id
        );
        if let Some(icon) = &self.icon {
            anyhow::ensure!(
                icon.starts_with("mdi:")
                    && icon.len() <= 64
                    && !icon.chars().any(|c| c.is_control() || c.is_whitespace()),
                "Custom command '{}' icon must look like 'mdi:icon-name'",
                self.id
            );
        }
        let kinds = usize::from(self.url.is_some())
            + usize::from(self.program.is_some())
            + usize::from(self.keys.is_some());
        anyhow::ensure!(
            kinds == 1,
            "Custom command '{}' must specify exactly one of url, program, or keys",
            self.id
        );
        if let Some(raw_url) = &self.url {
            let parsed = url::Url::parse(raw_url)
                .map_err(|_| anyhow::anyhow!("Custom command '{}' has an invalid URL", self.id))?;
            anyhow::ensure!(
                matches!(parsed.scheme(), "http" | "https"),
                "Custom command '{}' URL must use http or https",
                self.id
            );
        }
        if let Some(program) = &self.program {
            anyhow::ensure!(
                !program.trim().is_empty() && !program.chars().any(char::is_control),
                "Custom command '{}' program must not be empty or contain control characters",
                self.id
            );
        }
        if let Some(keys) = &self.keys {
            anyhow::ensure!(
                !keys.trim().is_empty() && !keys.chars().any(char::is_control),
                "Custom command '{}' keys must not be empty",
                self.id
            );
        }
        if let Some(timeout) = self.timeout_secs {
            anyhow::ensure!(
                (1..=300).contains(&timeout),
                "Custom command '{}' timeout_secs must be 1 to 300",
                self.id
            );
        }
        Ok(())
    }

    pub fn default_icon(&self) -> &str {
        if let Some(icon) = &self.icon {
            return icon;
        }
        if self.url.is_some() {
            "mdi:open-in-new"
        } else if self.keys.is_some() {
            "mdi:keyboard"
        } else {
            "mdi:console-line"
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntityCategory {
    Diagnostic,
}

impl EntityCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Diagnostic => "diagnostic",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Entity {
    MicrophoneUse,
    CameraUse,
    SpeakerMute,
    SpeakerVolume,
    PlayPause,
    PreviousTrack,
    NextTrack,
    MediaPlayer,
    CpuUsage,
    CpuTemperature,
    GpuUsage,
    GpuTemperature,
    RamUsage,
    DiskUsage,
    Battery,
    AcPower,
    LidState,
    ChipTemperature,
    Session,
    UserIdle,
    ActiveWindow,
    ActiveWindowTitle,
    Network,
    Notifications,
    CustomCommands,
}

impl Entity {
    pub const ALL: [Self; 24] = [
        Self::MicrophoneUse,
        Self::CameraUse,
        Self::SpeakerMute,
        Self::SpeakerVolume,
        Self::PlayPause,
        Self::PreviousTrack,
        Self::NextTrack,
        Self::MediaPlayer,
        Self::CpuUsage,
        Self::CpuTemperature,
        Self::GpuUsage,
        Self::GpuTemperature,
        Self::RamUsage,
        Self::DiskUsage,
        Self::Battery,
        Self::AcPower,
        Self::LidState,
        Self::ChipTemperature,
        Self::Session,
        Self::UserIdle,
        Self::ActiveWindow,
        Self::ActiveWindowTitle,
        Self::Network,
        Self::Notifications,
    ];

    #[cfg(any(target_os = "macos", test))]
    pub const MEDIA_KEY_CONTROLS: [Self; 4] = [
        Self::PlayPause,
        Self::PreviousTrack,
        Self::NextTrack,
        Self::MediaPlayer,
    ];

    pub const fn is_supported(self) -> bool {
        !matches!(self, Self::CameraUse)
            || cfg!(any(target_os = "macos", windows, target_os = "linux"))
    }

    /// Home Assistant MQTT discovery `entity_category` for this entity.
    ///
    /// `None` places the entity in HA's primary Controls or Sensors section.
    /// Diagnostic sensors stay under HA's Diagnostic section and off auto-generated dashboards.
    pub const fn ha_category(self) -> Option<EntityCategory> {
        match self {
            Self::CpuUsage
            | Self::CpuTemperature
            | Self::GpuUsage
            | Self::GpuTemperature
            | Self::ChipTemperature
            | Self::RamUsage
            | Self::DiskUsage
            | Self::ActiveWindowTitle
            | Self::Network => Some(EntityCategory::Diagnostic),
            Self::MicrophoneUse
            | Self::CameraUse
            | Self::SpeakerMute
            | Self::SpeakerVolume
            | Self::PlayPause
            | Self::PreviousTrack
            | Self::NextTrack
            | Self::MediaPlayer
            | Self::Battery
            | Self::AcPower
            | Self::LidState
            | Self::Session
            | Self::UserIdle
            | Self::ActiveWindow
            | Self::Notifications
            | Self::CustomCommands => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExposurePreset {
    Minimal,
    Recommended,
    Everything,
}

impl ExposurePreset {
    pub const ALL: [Self; 3] = [Self::Minimal, Self::Recommended, Self::Everything];

    pub const fn title(self) -> &'static str {
        match self {
            Self::Minimal => "Minimal",
            Self::Recommended => "Recommended",
            Self::Everything => "Everything",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Minimal => "Mic & camera use sensors only. Quiet and private.",
            Self::Recommended => "Speaker, playback, battery, lock & idle, notifications.",
            Self::Everything => "All controls, sensors, and diagnostic system readings.",
        }
    }

    pub const fn includes(self, entity: Entity) -> bool {
        match self {
            Self::Minimal => matches!(entity, Entity::MicrophoneUse | Entity::CameraUse),
            Self::Recommended => matches!(
                entity,
                Entity::SpeakerMute
                    | Entity::SpeakerVolume
                    | Entity::PlayPause
                    | Entity::PreviousTrack
                    | Entity::NextTrack
                    | Entity::Battery
                    | Entity::AcPower
                    | Entity::LidState
                    | Entity::Session
                    | Entity::UserIdle
                    | Entity::Notifications
            ),
            Self::Everything => true,
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub node: String,
    pub tls: bool,
    pub tls_ca_file: Option<PathBuf>,
    pub remote_lock: Option<bool>,
    pub remote_shutdown: Option<bool>,
    pub remote_sleep: Option<bool>,
    pub remote_restart: Option<bool>,
    pub remote_display_off: Option<bool>,
    pub remote_wake: Option<bool>,
    pub wake_mac: Option<String>,
    pub mqtt_power_switch: bool,
    pub expose_mic: bool,
    pub expose_speaker: bool,
    pub expose_media: bool,
    pub expose_system: bool,
    pub system_discovery: bool,
    #[serde(skip)]
    pub camera_discovery: bool,
    pub entities: BTreeMap<Entity, bool>,
    pub metric_interval_secs: u32,
    pub mpd_port: u16,
    pub mpd_password: String,
    #[serde(skip)]
    pub password_locked: bool,
    #[serde(skip)]
    pub mpd_password_locked: bool,
    #[serde(skip)]
    pub password_unloaded: bool,
    pub custom_commands: Vec<CustomCommand>,
    pub host_features: bool,
    pub widgets_enabled: bool,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: Self::default_port(false),
            username: String::new(),
            password: String::new(),
            node: if cfg!(windows) {
                "pc"
            } else if cfg!(target_os = "linux") {
                "linux"
            } else {
                "mac"
            }
            .into(),
            tls: false,
            tls_ca_file: None,
            remote_lock: None,
            remote_shutdown: None,
            remote_sleep: None,
            remote_restart: None,
            remote_display_off: None,
            remote_wake: None,
            wake_mac: None,
            mqtt_power_switch: false,
            expose_mic: true,
            expose_speaker: true,
            expose_media: true,
            expose_system: false,
            system_discovery: false,
            camera_discovery: false,
            entities: BTreeMap::new(),
            metric_interval_secs: Self::DEFAULT_METRIC_INTERVAL_SECS,
            mpd_port: Self::DEFAULT_MPD_PORT,
            mpd_password: String::new(),
            password_locked: false,
            mpd_password_locked: false,
            password_unloaded: false,
            custom_commands: Vec::new(),
            host_features: true,
            widgets_enabled: false,
        }
    }
}
impl Config {
    pub const MIN_METRIC_INTERVAL_SECS: u32 = 5;
    pub const MAX_METRIC_INTERVAL_SECS: u32 = 3600;
    pub const DEFAULT_METRIC_INTERVAL_SECS: u32 = 30;
    pub const DEFAULT_MPD_PORT: u16 = 6600;

    pub const fn default_port(tls: bool) -> u16 {
        if tls { 8883 } else { 1883 }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let cfg: Self = match fs::read_to_string(path) {
            Ok(s) => {
                let mut doc: toml::Table =
                    toml::from_str(&s).map_err(|_| anyhow::anyhow!("Invalid config.toml"))?;
                let has_port = doc.contains_key("port");
                if let Some(entities) = doc.get_mut("entities").and_then(toml::Value::as_table_mut)
                {
                    entities.remove("microphone");
                }
                let camera_discovery = take_legacy_camera_discovery(&mut doc);
                let mut config: Self = doc
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("Invalid config.toml"))?;
                config.camera_discovery = camera_discovery;
                if !has_port {
                    config.port = Self::default_port(config.tls);
                }
                config
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self {
                expose_mic: false,
                expose_speaker: false,
                expose_media: false,
                ..Self::default()
            },
            Err(e) => return Err(e.into()),
        };
        cfg.validate_node()?;
        cfg.validate_metric_interval()?;
        cfg.validate_custom_commands()?;
        // If passwords were migrated to the keychain, fetch them back only when the
        // corresponding feature is enabled/configured so fresh/plugins-only startups never
        // block on an OS keychain prompt.
        let mut cfg = cfg;
        cfg.load_secrets();
        Ok(cfg)
    }

    pub fn load_secrets(&mut self) {
        let has_broker = self.host_features && !self.host.trim().is_empty();
        if self.password.is_empty() && !self.host.trim().is_empty() {
            if has_broker {
                self.password_unloaded = false;
                match crate::keychain::get("mqtt-password") {
                    Ok(Some(password)) => {
                        self.password = password;
                        self.password_locked = false;
                    }
                    Ok(None) => self.password_locked = false,
                    Err(_) => self.password_locked = true,
                }
            } else {
                self.password_unloaded = true;
            }
        }
        if self.mpd_password.is_empty()
            && (has_broker || (self.host_features && self.exposes(Entity::MediaPlayer)))
        {
            match crate::keychain::get("mpd-password") {
                Ok(Some(password)) => {
                    self.mpd_password = password;
                    self.mpd_password_locked = false;
                }
                Ok(None) => self.mpd_password_locked = false,
                Err(_) => self.mpd_password_locked = true,
            }
        }
    }
    fn validate_node(&self) -> Result<()> {
        anyhow::ensure!(
            (1..=48).contains(&self.node.len())
                && self
                    .node
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_'),
            "node must contain 1–48 lowercase letters, digits, or underscores"
        );
        Ok(())
    }

    #[cfg(test)]
    fn wake_address(&self) -> Option<[u8; 6]> {
        self.wake_addresses()?.into_iter().next()
    }

    pub fn wake_addresses(&self) -> Option<Vec<[u8; 6]>> {
        let raw = self.wake_mac.as_deref()?;
        let mut addresses = Vec::new();
        for segment in raw.split(',') {
            let trimmed = segment.trim();
            let mac = parse_mac(trimmed)?;
            if !addresses.contains(&mac) {
                addresses.push(mac);
            }
        }
        (!addresses.is_empty()).then_some(addresses)
    }

    pub fn native_wake_macs(&self) -> Vec<String> {
        if self.remote_wake != Some(true) {
            return Vec::new();
        }
        self.wake_addresses()
            .unwrap_or_default()
            .into_iter()
            .map(|mac| mac.map(|byte| format!("{byte:02x}")).join(":"))
            .collect()
    }

    #[cfg(test)]
    pub fn native_wake_mac(&self) -> Option<String> {
        self.native_wake_macs().into_iter().next()
    }

    pub fn can_combine_power(&self) -> bool {
        self.remote_wake == Some(true) && self.remote_shutdown == Some(true)
    }

    pub fn any_remote_power(&self) -> bool {
        [
            self.remote_lock,
            self.remote_shutdown,
            self.remote_sleep,
            self.remote_restart,
            self.remote_display_off,
        ]
        .contains(&Some(true))
    }

    pub fn playback_enabled(&self) -> bool {
        [
            Entity::SpeakerMute,
            Entity::SpeakerVolume,
            Entity::PlayPause,
            Entity::PreviousTrack,
            Entity::NextTrack,
            Entity::MediaPlayer,
        ]
        .into_iter()
        .any(|entity| self.exposes(entity))
    }

    #[cfg(any(target_os = "macos", test))]
    pub fn newly_exposed_media_keys(&self, previous: &Self) -> bool {
        Entity::MEDIA_KEY_CONTROLS
            .into_iter()
            .any(|entity| self.exposes(entity) && !previous.exposes(entity))
    }

    pub fn exposes(&self, entity: Entity) -> bool {
        if !entity.is_supported() {
            return false;
        }
        self.entities.get(&entity).copied().unwrap_or(match entity {
            Entity::MicrophoneUse
            | Entity::CameraUse
            | Entity::MediaPlayer
            | Entity::ActiveWindow
            | Entity::ActiveWindowTitle
            | Entity::Network
            | Entity::Notifications => false,
            Entity::CustomCommands => !self.custom_commands.is_empty(),
            Entity::SpeakerMute | Entity::SpeakerVolume => self.expose_speaker,
            Entity::PlayPause | Entity::PreviousTrack | Entity::NextTrack => self.expose_media,
            Entity::CpuUsage
            | Entity::CpuTemperature
            | Entity::GpuUsage
            | Entity::GpuTemperature
            | Entity::RamUsage
            | Entity::DiskUsage
            | Entity::Battery
            | Entity::AcPower
            | Entity::LidState
            | Entity::ChipTemperature
            | Entity::Session
            | Entity::UserIdle => self.expose_system,
        })
    }

    pub fn set_exposed(&mut self, entity: Entity, enabled: bool) {
        self.entities.insert(entity, enabled);
    }

    pub fn apply_preset(&mut self, preset: ExposurePreset) {
        for entity in Entity::ALL {
            self.set_exposed(entity, preset.includes(entity) && entity.is_supported());
        }
    }

    pub fn matching_preset(&self) -> Option<ExposurePreset> {
        ExposurePreset::ALL.into_iter().find(|&preset| {
            Entity::ALL.into_iter().all(|entity| {
                self.exposes(entity) == (preset.includes(entity) && entity.is_supported())
            })
        })
    }

    pub fn exposed_count(&self) -> (usize, usize) {
        let supported: Vec<_> = Entity::ALL
            .into_iter()
            .filter(|e| e.is_supported())
            .collect();
        let enabled = supported.iter().filter(|&&e| self.exposes(e)).count();
        (enabled, supported.len())
    }

    pub fn exposes_metrics(&self) -> bool {
        [
            Entity::CpuUsage,
            Entity::CpuTemperature,
            Entity::GpuUsage,
            Entity::GpuTemperature,
            Entity::RamUsage,
            Entity::DiskUsage,
            Entity::Battery,
            Entity::AcPower,
            Entity::LidState,
            Entity::ChipTemperature,
        ]
        .into_iter()
        .any(|entity| self.exposes(entity))
    }

    pub fn active_window_enabled(&self) -> bool {
        self.exposes(Entity::ActiveWindow) || self.exposes(Entity::ActiveWindowTitle)
    }

    pub fn custom_commands_enabled(&self) -> bool {
        self.custom_commands.iter().any(|cmd| cmd.enabled)
    }

    fn validate_custom_commands(&self) -> Result<()> {
        let mut seen = BTreeSet::new();
        for cmd in &self.custom_commands {
            cmd.validate()?;
            anyhow::ensure!(
                seen.insert(cmd.id.as_str()),
                "Duplicate custom command id '{}'",
                cmd.id
            );
        }
        Ok(())
    }

    fn validate_metric_interval(&self) -> Result<()> {
        anyhow::ensure!(
            (Self::MIN_METRIC_INTERVAL_SECS..=Self::MAX_METRIC_INTERVAL_SECS)
                .contains(&self.metric_interval_secs),
            "Hardware send interval must be 5 to 3600 seconds"
        );
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_node()?;
        self.validate_metric_interval()?;
        self.validate_custom_commands()?;
        anyhow::ensure!(
            !self.host.contains("://")
                && !self.host.chars().any(|c| c.is_whitespace()
                    || c.is_control()
                    || c == '/'
                    || c == '['
                    || c == ']'),
            "Enter a broker IP or hostname, not a URL"
        );
        anyhow::ensure!(
            !self.host.is_empty() || !self.any_remote_power(),
            "Enter an MQTT broker address for remote power controls"
        );
        anyhow::ensure!(
            !self.host.contains(':') || self.host.parse::<std::net::Ipv6Addr>().is_ok(),
            "Enter the port in the separate Port field"
        );
        anyhow::ensure!(self.port != 0, "Port must be 1 to 65535");
        anyhow::ensure!(self.mpd_port != 0, "MPD port must be 1 to 65535");
        anyhow::ensure!(
            !self
                .mpd_password
                .chars()
                .any(|c| c.is_control() || c == '"'),
            "MPD password must not contain control characters or quotes"
        );
        anyhow::ensure!(
            self.password.is_empty() || !self.username.is_empty(),
            "Enter a username with the password"
        );
        anyhow::ensure!(
            self.tls || self.tls_ca_file.is_none(),
            "Set tls = true to use tls_ca_file"
        );
        anyhow::ensure!(
            self.tls_ca_file
                .as_ref()
                .is_none_or(|p| !p.as_os_str().is_empty()),
            "TLS CA file path must not be empty"
        );
        anyhow::ensure!(
            self.remote_wake != Some(true) || self.wake_addresses().is_some(),
            "Enter the wake adapter MAC address, e.g. 00:11:22:33:44:55"
        );
        anyhow::ensure!(
            !self.mqtt_power_switch || self.can_combine_power(),
            "Enable Wake-on-LAN and Remote shutdown to combine power"
        );
        Ok(())
    }
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    pub fn transport(&self, path: &Path) -> Result<rumqttc::Transport> {
        use anyhow::Context;
        use rumqttc::Transport;

        self.validate()?;
        if !self.tls {
            return Ok(Transport::tcp());
        }
        let ca = self
            .tls_ca_file
            .as_ref()
            .map(|file| {
                fs::read(path.with_file_name(file)).context("Could not read the TLS CA file")
            })
            .transpose()?;
        #[cfg(target_os = "macos")]
        let tls = macos_tls(ca.as_deref())?;
        #[cfg(any(windows, target_os = "linux"))]
        let tls = match ca {
            Some(ca) => rumqttc::TlsConfiguration::SimpleNative {
                ca,
                client_auth: None,
            },
            None => rumqttc::TlsConfiguration::Native,
        };
        Ok(Transport::tls_with_config(tls))
    }
    pub fn save_mpd_password(path: &Path, password: &str) -> Result<()> {
        if password.is_empty() {
            return Ok(());
        }
        let _guard = CONFIG_SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let stored_in_keychain = crate::keychain::set("mpd-password", password)?;
        let mut doc: toml::Table = match fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
            Err(e) => return Err(e.into()),
        };
        if stored_in_keychain {
            if doc.remove("mpd_password").is_none() {
                return Ok(());
            }
        } else {
            doc.insert("mpd_password".into(), toml::Value::String(password.into()));
        }
        let bytes = toml::to_string(&doc)?;
        crate::atomic_file::replace(path, bytes.as_bytes())?;
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let _guard = CONFIG_SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let disk_password = if self.password.is_empty() {
            if !self.password_locked
                && !self.password_unloaded
                && self.host_features
                && !self.host.trim().is_empty()
            {
                let _ = crate::keychain::delete("mqtt-password");
            }
            String::new()
        } else if crate::keychain::set("mqtt-password", &self.password)? {
            String::new()
        } else {
            self.password.clone()
        };
        // MPD password is auto-generated by the agent; an empty field in a UI snapshot must not wipe it.
        let disk_mpd_password = if self.mpd_password.is_empty() {
            None
        } else if crate::keychain::set("mpd-password", &self.mpd_password)? {
            Some(String::new())
        } else {
            Some(self.mpd_password.clone())
        };
        // Preserve any existing shortcut and unrelated keys. Never log credentials.
        let mut doc: toml::Table = match fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
            Err(e) => return Err(e.into()),
        };
        let camera_discovery = take_legacy_camera_discovery(&mut doc);
        if self.camera_discovery || camera_discovery {
            // Keep clearing the retired switch when Home Assistant reconnects.
            doc.insert("camera_discovery".into(), toml::Value::Boolean(true));
        }
        for (k, v) in [
            ("host", &self.host),
            ("username", &self.username),
            ("password", &disk_password),
            ("node", &self.node),
        ] {
            doc.insert(k.into(), toml::Value::String(v.clone()));
        }
        doc.insert("port".into(), toml::Value::Integer(self.port.into()));
        doc.insert("tls".into(), toml::Value::Boolean(self.tls));
        for (key, value) in [
            ("remote_lock", self.remote_lock),
            ("remote_shutdown", self.remote_shutdown),
            ("remote_sleep", self.remote_sleep),
            ("remote_restart", self.remote_restart),
            ("remote_display_off", self.remote_display_off),
            ("remote_wake", self.remote_wake),
        ] {
            if let Some(value) = value {
                doc.insert(key.into(), toml::Value::Boolean(value));
            } else {
                doc.remove(key);
            }
        }
        if let Some(mac) = &self.wake_mac {
            doc.insert("wake_mac".into(), toml::Value::String(mac.clone()));
        } else {
            doc.remove("wake_mac");
        }
        doc.remove("combine_power");
        doc.insert(
            "mqtt_power_switch".into(),
            toml::Value::Boolean(self.mqtt_power_switch),
        );
        doc.insert(
            "host_features".into(),
            toml::Value::Boolean(self.host_features),
        );
        doc.insert(
            "widgets_enabled".into(),
            toml::Value::Boolean(self.widgets_enabled),
        );
        doc.insert(
            "metric_interval_secs".into(),
            toml::Value::Integer(self.metric_interval_secs.into()),
        );
        if self.mpd_port != Self::DEFAULT_MPD_PORT || doc.contains_key("mpd_port") {
            doc.insert(
                "mpd_port".into(),
                toml::Value::Integer(self.mpd_port.into()),
            );
        }
        if let Some(disk_mpd_password) = disk_mpd_password {
            if !disk_mpd_password.is_empty() {
                doc.insert(
                    "mpd_password".into(),
                    toml::Value::String(disk_mpd_password),
                );
            } else {
                doc.remove("mpd_password");
            }
        }
        if self.entities.is_empty() {
            doc.remove("entities");
        } else {
            let mut entities = toml::map::Map::new();
            for (entity, enabled) in &self.entities {
                if *entity != Entity::CustomCommands {
                    entities.insert(entity_key(*entity).into(), toml::Value::Boolean(*enabled));
                }
            }
            if entities.is_empty() {
                doc.remove("entities");
            } else {
                doc.insert("entities".into(), toml::Value::Table(entities));
            }
        }
        doc.insert("expose_mic".into(), toml::Value::Boolean(self.expose_mic));
        doc.insert(
            "expose_speaker".into(),
            toml::Value::Boolean(self.expose_speaker),
        );
        doc.insert(
            "expose_media".into(),
            toml::Value::Boolean(self.expose_media),
        );
        if self.exposes_metrics()
            || self.exposes(Entity::Session)
            || self.exposes(Entity::UserIdle)
            || self.expose_system
            || ["system_discovery", "expose_system"]
                .into_iter()
                .any(|key| doc.get(key).and_then(toml::Value::as_bool) == Some(true))
        {
            doc.insert("system_discovery".into(), toml::Value::Boolean(true));
        }
        doc.insert(
            "expose_system".into(),
            toml::Value::Boolean(self.expose_system),
        );
        if self.custom_commands.is_empty() {
            doc.remove("custom_commands");
        } else {
            let values = self
                .custom_commands
                .iter()
                .map(toml::Value::try_from)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            doc.insert("custom_commands".into(), toml::Value::Array(values));
        }
        if let Some(ca_file) = &self.tls_ca_file {
            let ca_file = ca_file
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("TLS CA file path must be UTF-8"))?;
            doc.insert("tls_ca_file".into(), toml::Value::String(ca_file.into()));
        } else {
            doc.remove("tls_ca_file");
        }
        let bytes = toml::to_string(&doc)?;
        crate::atomic_file::replace(path, bytes.as_bytes())?;
        Ok(())
    }
}

fn parse_mac(raw: &str) -> Option<[u8; 6]> {
    let mut parts = raw.split([':', '-']);
    let mut mac = [0; 6];
    for byte in &mut mac {
        let part = parts.next()?;
        if part.len() != 2 || !part.bytes().all(|value| value.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    (parts.next().is_none() && mac != [0; 6] && mac[0] & 1 == 0).then_some(mac)
}

fn take_legacy_camera_discovery(doc: &mut toml::Table) -> bool {
    let entity = doc
        .get_mut("entities")
        .and_then(toml::Value::as_table_mut)
        .and_then(|entities| entities.remove("camera"));
    let exposure = doc.remove("expose_camera");
    let discovery = doc.remove("camera_discovery");
    [entity, exposure, discovery]
        .into_iter()
        .flatten()
        .any(|value| value.as_bool() == Some(true))
}

fn entity_key(entity: Entity) -> &'static str {
    match entity {
        Entity::MicrophoneUse => "microphone_use",
        Entity::CameraUse => "camera_use",
        Entity::SpeakerMute => "speaker_mute",
        Entity::SpeakerVolume => "speaker_volume",
        Entity::PlayPause => "play_pause",
        Entity::PreviousTrack => "previous_track",
        Entity::NextTrack => "next_track",
        Entity::MediaPlayer => "media_player",
        Entity::CpuUsage => "cpu_usage",
        Entity::CpuTemperature => "cpu_temperature",
        Entity::GpuUsage => "gpu_usage",
        Entity::GpuTemperature => "gpu_temperature",
        Entity::RamUsage => "ram_usage",
        Entity::DiskUsage => "disk_usage",
        Entity::Battery => "battery",
        Entity::AcPower => "ac_power",
        Entity::LidState => "lid_state",
        Entity::ChipTemperature => "chip_temperature",
        Entity::Session => "session",
        Entity::UserIdle => "user_idle",
        Entity::ActiveWindow => "active_window",
        Entity::ActiveWindowTitle => "active_window_title",
        Entity::Network => "network",
        Entity::Notifications => "notifications",
        Entity::CustomCommands => "custom_commands",
    }
}

#[cfg(target_os = "macos")]
fn macos_tls(ca: Option<&[u8]>) -> Result<rumqttc::TlsConfiguration> {
    use anyhow::Context;
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    use rustls_platform_verifier::Verifier;
    use std::sync::Arc;

    // Secure Transport stops at TLS 1.2. Use rustls for the handshake and
    // retain macOS trust evaluation, including any broker CA supplied by the user.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = if let Some(pem) = ca {
        let roots = CertificateDer::pem_slice_iter(pem)
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Could not parse the TLS CA file")?;
        anyhow::ensure!(
            !roots.is_empty(),
            "The TLS CA file contains no certificates"
        );
        Verifier::new_with_extra_roots(roots, provider.clone())?
    } else {
        Verifier::new(provider.clone())?
    };
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(config.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_wake_validates_without_a_broker() -> Result<()> {
        let mut config = Config {
            remote_wake: Some(true),
            wake_mac: Some("00-11-22-33-44-AA".into()),
            ..Config::default()
        };
        config.validate()?;
        assert_eq!(
            config.native_wake_mac().as_deref(),
            Some("00:11:22:33:44:aa")
        );
        config.wake_mac = Some("00-11-22-33-44-AA, 66:77:88:99:AA:BB, 00:11:22:33:44:aa".into());
        config.validate()?;
        assert_eq!(
            config.native_wake_macs(),
            vec!["00:11:22:33:44:aa", "66:77:88:99:aa:bb"]
        );
        config.wake_mac = Some("00:11:22:33:44:aa, invalid".into());
        assert!(config.validate().is_err());
        config.wake_mac = Some("00-11-22-33-44-AA".into());
        config.remote_shutdown = Some(true);
        assert!(config.validate().is_err());
        Ok(())
    }

    #[test]
    fn entity_overrides_preserve_legacy_fallback_and_interval_bounds() -> Result<()> {
        let mut legacy = Config {
            expose_system: true,
            ..Config::default()
        };
        assert!(legacy.exposes(Entity::ChipTemperature));
        assert!(legacy.exposes(Entity::CpuUsage));
        legacy.set_exposed(Entity::ChipTemperature, false);
        assert!(!legacy.exposes(Entity::ChipTemperature));
        assert!(legacy.exposes(Entity::CpuUsage));
        legacy.set_exposed(Entity::PlayPause, true);
        assert!(legacy.exposes(Entity::PlayPause));

        legacy.metric_interval_secs = Config::MIN_METRIC_INTERVAL_SECS;
        legacy.validate()?;
        legacy.metric_interval_secs = Config::MAX_METRIC_INTERVAL_SECS;
        legacy.validate()?;
        legacy.metric_interval_secs = Config::MIN_METRIC_INTERVAL_SECS - 1;
        assert!(legacy.validate().is_err());
        legacy.metric_interval_secs = Config::MAX_METRIC_INTERVAL_SECS + 1;
        assert!(legacy.validate().is_err());
        Ok(())
    }

    #[test]
    fn custom_commands_validate_and_roundtrip_config() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "mic-custom-cmds-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");
        let result = (|| -> Result<()> {
            let mut cfg = Config {
                node: "mac".into(),
                ..Config::default()
            };
            assert!(!cfg.custom_commands_enabled());
            assert!(!cfg.exposes(Entity::ActiveWindow));
            assert!(!cfg.exposes(Entity::ActiveWindowTitle));
            assert!(!cfg.exposes(Entity::Network));
            assert!(!cfg.exposes(Entity::Notifications));

            cfg.custom_commands.push(CustomCommand {
                id: "open_ha".into(),
                name: "Open Home Assistant".into(),
                icon: Some("mdi:home-assistant".into()),
                enabled: true,
                url: Some("https://homeassistant.local:8123".into()),
                program: None,
                args: Vec::new(),
                working_dir: None,
                keys: None,
                timeout_secs: None,
            });
            cfg.custom_commands.push(CustomCommand {
                id: "mute_discord".into(),
                name: "Toggle Discord Mute".into(),
                icon: None,
                enabled: true,
                url: None,
                program: None,
                args: Vec::new(),
                working_dir: None,
                keys: Some("Ctrl+Shift+M".into()),
                timeout_secs: None,
            });
            assert!(cfg.custom_commands_enabled());
            cfg.set_exposed(Entity::ActiveWindow, true);
            cfg.set_exposed(Entity::Network, true);
            cfg.set_exposed(Entity::Notifications, true);
            cfg.save(&path)?;

            let loaded = Config::load(&path)?;
            assert_eq!(loaded.custom_commands, cfg.custom_commands);
            assert!(loaded.custom_commands_enabled());
            assert!(loaded.exposes(Entity::ActiveWindow));
            assert!(!loaded.exposes(Entity::ActiveWindowTitle));
            assert!(loaded.exposes(Entity::Network));
            assert!(loaded.exposes(Entity::Notifications));

            // Entity presets do not disable individually exposed custom commands.
            cfg.apply_preset(ExposurePreset::Minimal);
            assert!(cfg.custom_commands_enabled());

            // Hiding every command disables custom command exposure without removing definitions.
            for cmd in &mut cfg.custom_commands {
                cmd.enabled = false;
            }
            assert!(!cfg.custom_commands_enabled());

            // Reject invalid URL scheme, duplicate IDs, and multi-action specs.
            let mut bad = cfg.clone();
            bad.custom_commands[0].url = Some("file:///etc/passwd".into());
            assert!(bad.validate().is_err());

            let mut dup = cfg.clone();
            let clone_cmd = dup.custom_commands[0].clone();
            dup.custom_commands.push(clone_cmd);
            assert!(dup.validate().is_err());

            let mut multi = cfg.clone();
            multi.custom_commands[0].keys = Some("Ctrl+A".into());
            assert!(multi.validate().is_err());
            Ok(())
        })();
        let _ = fs::remove_dir_all(dir);
        result
    }

    #[test]
    fn config_roundtrip_preserves_other_keys() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "mic-mqtt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");
        let result = (|| -> Result<()> {
            let fresh = Config::load(&path)?;
            assert!(fresh.host.is_empty() && !fresh.tls && fresh.port == 1883);
            assert!(!fresh.expose_mic && !fresh.expose_speaker && !fresh.expose_media);
            assert!(!fresh.playback_enabled());
            assert_eq!((fresh.remote_lock, fresh.remote_shutdown), (None, None));
            fs::write(&path, "node = 'pc'\n")?;
            let installer_stub = Config::load(&path)?;
            assert!(!installer_stub.tls && installer_stub.port == 1883);
            fs::write(&path, "host = 'broker.local'\n")?;
            let legacy = Config::load(&path)?;
            assert!(!legacy.tls && legacy.port == 1883);
            assert!(legacy.expose_mic && legacy.expose_speaker && legacy.expose_media);
            assert!(legacy.playback_enabled());
            assert!(!legacy.exposes(Entity::MicrophoneUse));
            assert!(!legacy.exposes(Entity::CameraUse));
            fs::write(&path, "host = 'broker.local'\nport = 1884\n")?;
            let custom = Config::load(&path)?;
            assert!(!custom.tls && custom.port == 1884);
            fs::write(&path, "host = 'broker.local'\ntls = true\n")?;
            let tls = Config::load(&path)?;
            assert!(tls.tls && tls.port == 8883);
            #[cfg(target_os = "macos")]
            assert!(matches!(
                tls.transport(&path)?,
                rumqttc::Transport::Tls(rumqttc::TlsConfiguration::Rustls(_))
            ));
            #[cfg(any(windows, target_os = "linux"))]
            assert!(matches!(
                tls.transport(&path)?,
                rumqttc::Transport::Tls(rumqttc::TlsConfiguration::Native)
            ));
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            assert!(matches!(legacy.transport(&path)?, rumqttc::Transport::Tcp));
            fs::write(
                &path,
                "hotkey = 'Ctrl+Shift+F9'\nnode = 'pc'\ntls = true\ntls_ca_file = 'broker-ca.pem'\n",
            )?;
            let persisted = Config::load(&path)?;
            assert!(persisted.tls);
            assert_eq!(
                persisted.tls_ca_file.as_deref(),
                Some(Path::new("broker-ca.pem"))
            );
            let mut cfg = Config::load(&path)?;
            cfg.host = "192.168.1.3".into();
            cfg.port = 1884;
            cfg.username = "home".into();
            cfg.password = "a\"b\\c".into();
            cfg.save(&path)?;
            let disk_table: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
            assert_eq!(disk_table["password"].as_str(), Some(""));
            assert!(cfg == Config::load(&path)?);
            cfg.remote_lock = Some(true);
            cfg.remote_shutdown = Some(false);
            cfg.remote_wake = Some(true);
            cfg.wake_mac = Some("00:11:22:33:44:55".into());
            cfg.expose_mic = false;
            cfg.expose_speaker = false;
            cfg.expose_media = true;
            cfg.save(&path)?;
            assert!(cfg == Config::load(&path)?);
            assert!(cfg.playback_enabled());
            cfg.set_exposed(Entity::SpeakerVolume, false);
            cfg.set_exposed(Entity::ChipTemperature, true);
            cfg.set_exposed(Entity::MicrophoneUse, true);
            cfg.set_exposed(Entity::CameraUse, true);
            cfg.metric_interval_secs = 75;
            cfg.save(&path)?;
            let saved_config = Config::load(&path)?;
            assert!(!saved_config.exposes(Entity::SpeakerVolume));
            assert!(saved_config.exposes(Entity::ChipTemperature));
            assert!(saved_config.exposes(Entity::MicrophoneUse));
            assert_eq!(
                saved_config.exposes(Entity::CameraUse),
                cfg!(any(target_os = "macos", windows, target_os = "linux"))
            );
            assert!(!saved_config.exposes(Entity::CpuUsage));
            assert!(!saved_config.exposes(Entity::Session));
            assert_eq!(saved_config.metric_interval_secs, 75);
            let saved: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
            assert!(!saved.contains_key("camera_discovery"));
            assert!(!saved.contains_key("expose_camera"));
            assert_eq!(saved["system_discovery"].as_bool(), Some(true));
            assert_eq!(cfg.wake_address(), Some([0, 17, 34, 51, 68, 85]));
            cfg.wake_mac = Some("01:11:22:33:44:55".into());
            assert!(cfg.save(&path).is_err());
            cfg.remote_wake = Some(false);
            let table: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
            assert_eq!(
                table.get("hotkey").and_then(|v| v.as_str()),
                Some("Ctrl+Shift+F9")
            );
            cfg.host = "http://ha:8123".into();
            assert!(cfg.save(&path).is_err());
            cfg.host = "broker.local".into();
            cfg.port = 0;
            assert!(cfg.validate().is_err());
            crate::keychain::delete("mqtt-password")?;
            for legacy_keys in [
                "expose_camera = true\n",
                "camera_discovery = true\n",
                "[entities]\ncamera = true\n",
            ] {
                fs::write(&path, format!("node = 'pc'\n{legacy_keys}"))?;
                let upgraded = Config::load(&path)?;
                assert!(upgraded.camera_discovery);
                upgraded.save(&path)?;
                let saved: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
                assert!(!saved.contains_key("expose_camera"));
                assert!(!saved.contains_key("entities"));
                assert!(Config::load(&path)?.camera_discovery);
            }
            Ok(())
        })();
        let _ = fs::remove_dir_all(dir);
        result
    }

    #[test]
    fn entity_categories_and_presets_match_expected_groups() {
        assert_eq!(Entity::Battery.ha_category(), None);
        assert_eq!(Entity::AcPower.ha_category(), None);
        assert_eq!(Entity::LidState.ha_category(), None);
        assert_eq!(Entity::ActiveWindow.ha_category(), None);
        assert_eq!(
            Entity::ActiveWindowTitle.ha_category(),
            Some(EntityCategory::Diagnostic)
        );
        assert_eq!(
            Entity::CpuUsage.ha_category(),
            Some(EntityCategory::Diagnostic)
        );
        assert_eq!(
            Entity::Network.ha_category(),
            Some(EntityCategory::Diagnostic)
        );
        assert_eq!(Entity::MicrophoneUse.ha_category(), None);

        let mut cfg = Config::default();
        for preset in ExposurePreset::ALL {
            cfg.apply_preset(preset);
            assert_eq!(cfg.matching_preset(), Some(preset));
        }
        cfg.apply_preset(ExposurePreset::Minimal);
        assert!(cfg.exposes(Entity::MicrophoneUse));
        assert!(!cfg.exposes(Entity::CpuUsage));
        assert!(!cfg.exposes(Entity::SpeakerVolume));

        cfg.apply_preset(ExposurePreset::Recommended);
        assert!(cfg.exposes(Entity::Battery));
        assert!(cfg.exposes(Entity::Session));
        assert!(cfg.exposes(Entity::Notifications));
        assert!(!cfg.exposes(Entity::MicrophoneUse));
        assert!(!cfg.exposes(Entity::ActiveWindowTitle));
        assert!(!cfg.exposes(Entity::CpuUsage));

        cfg.set_exposed(Entity::CpuUsage, true);
        assert_eq!(cfg.matching_preset(), None);
    }

    #[test]
    fn newly_exposed_media_keys_detects_new_playback_controls() {
        let mut previous = Config {
            expose_mic: false,
            expose_speaker: false,
            expose_media: false,
            ..Config::default()
        };
        let mut next = previous.clone();
        assert!(!next.newly_exposed_media_keys(&previous));

        next.set_exposed(Entity::SpeakerMute, true);
        next.set_exposed(Entity::SpeakerVolume, true);
        assert!(!next.newly_exposed_media_keys(&previous));

        for entity in Entity::MEDIA_KEY_CONTROLS {
            let mut enabled = previous.clone();
            enabled.set_exposed(entity, true);
            assert!(enabled.newly_exposed_media_keys(&previous));
            assert!(!enabled.newly_exposed_media_keys(&enabled));
            assert!(!previous.newly_exposed_media_keys(&enabled));
        }

        previous.apply_preset(ExposurePreset::Minimal);
        let mut recommended = previous.clone();
        recommended.apply_preset(ExposurePreset::Recommended);
        assert!(recommended.newly_exposed_media_keys(&previous));
        assert!(!recommended.newly_exposed_media_keys(&recommended));
    }

    #[test]
    fn save_preserves_keychain_passwords_when_keychain_read_is_locked() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "mic-cfg-keychain-locked-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");
        let result = (|| -> Result<()> {
            let initial = Config {
                host: "broker.local".into(),
                username: "hexa".into(),
                password: "mqtt-secret".into(),
                mpd_password: "mpd-secret".into(),
                ..Config::default()
            };
            initial.save(&path)?;

            crate::keychain::set_test_get_locked("mqtt-password", true);
            crate::keychain::set_test_get_locked("mpd-password", true);
            let mut loaded = Config::load(&path)?;
            assert!(loaded.password.is_empty());
            assert!(loaded.mpd_password.is_empty());
            assert!(loaded.password_locked);
            assert!(loaded.mpd_password_locked);

            // Saving an unrelated setting must not delete locked keychain entries.
            loaded.expose_system = true;
            loaded.save(&path)?;

            crate::keychain::set_test_get_locked("mqtt-password", false);
            crate::keychain::set_test_get_locked("mpd-password", false);
            let recovered = Config::load(&path)?;
            assert_eq!(recovered.password, "mqtt-secret");
            assert_eq!(recovered.mpd_password, "mpd-secret");
            assert!(recovered.expose_system);
            Ok(())
        })();
        crate::keychain::set_test_get_locked("mqtt-password", false);
        crate::keychain::set_test_get_locked("mpd-password", false);
        let _ = crate::keychain::delete("mqtt-password");
        let _ = crate::keychain::delete("mpd-password");
        let _ = fs::remove_dir_all(dir);
        result
    }

    #[test]
    fn save_mpd_password_and_empty_ui_save_do_not_clobber_each_other() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "mic-cfg-mpd-race-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");
        let result = (|| -> Result<()> {
            let mut ui_snapshot = Config {
                host: "broker.local".into(),
                ..Config::default()
            };
            ui_snapshot.save(&path)?;

            // Agent generates and persists MPD password without rewriting unrelated config keys.
            Config::save_mpd_password(&path, "generated-mpd-secret")?;
            let after_mpd = Config::load(&path)?;
            assert_eq!(after_mpd.host, "broker.local");
            assert_eq!(after_mpd.mpd_password, "generated-mpd-secret");

            // A stale UI snapshot (empty mpd_password) saving an unrelated field must keep it.
            ui_snapshot.expose_system = true;
            assert!(ui_snapshot.mpd_password.is_empty());
            ui_snapshot.save(&path)?;

            let final_cfg = Config::load(&path)?;
            assert!(final_cfg.expose_system);
            assert_eq!(final_cfg.mpd_password, "generated-mpd-secret");
            Ok(())
        })();
        let _ = crate::keychain::delete("mpd-password");
        let _ = fs::remove_dir_all(dir);
        result
    }

    #[test]
    fn toggling_host_features_off_and_on_preserves_mqtt_password_in_keychain() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "mic-cfg-host-toggle-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");
        let result = (|| -> Result<()> {
            let initial = Config {
                host: "broker.local".into(),
                username: "mqttuser".into(),
                password: "mqtt-secret-password".into(),
                mpd_password: "mpd-secret-password".into(),
                host_features: true,
                ..Config::default()
            };
            initial.save(&path)?;

            // Turn HA features off: keychain secrets stay intact.
            let mut off = Config::load(&path)?;
            off.host_features = false;
            off.save(&path)?;

            // Load while disabled: skips keychain, marks password_unloaded.
            let mut reloaded_off = Config::load(&path)?;
            assert!(reloaded_off.password.is_empty());
            assert!(reloaded_off.password_unloaded);

            // Even saving after flipping host_features without load_secrets must not wipe keychain.
            reloaded_off.host_features = true;
            reloaded_off.save(&path)?;
            assert_eq!(
                crate::keychain::get("mqtt-password")?.as_deref(),
                Some("mqtt-secret-password")
            );

            // Turn HA features back on with load_secrets: restores both passwords cleanly.
            let mut on = Config::load(&path)?;
            on.host_features = false;
            on.save(&path)?;
            let mut reenabled = Config::load(&path)?;
            reenabled.host_features = true;
            reenabled.load_secrets();
            reenabled.save(&path)?;
            assert_eq!(reenabled.password, "mqtt-secret-password");
            assert_eq!(reenabled.mpd_password, "mpd-secret-password");
            Ok(())
        })();
        let _ = crate::keychain::delete("mqtt-password");
        let _ = crate::keychain::delete("mpd-password");
        let _ = fs::remove_dir_all(dir);
        result
    }
}
