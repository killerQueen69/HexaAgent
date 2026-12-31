use crate::focus_target::Target as FocusTarget;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

pub const DEFAULT_HOTKEY: &str = "Ctrl+Shift+M";
pub const DEFAULT_DOOR_RELEASE_DELAY_SECS: u64 = 3;
pub const MAX_DOOR_RELEASE_DELAY_SECS: u64 = 60;

fn default_true() -> bool {
    true
}

fn default_hotkey() -> String {
    DEFAULT_HOTKEY.to_owned()
}

fn default_door_release_delay_secs() -> u64 {
    DEFAULT_DOOR_RELEASE_DELAY_SECS
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginConfig {
    #[serde(default = "default_true")]
    pub door_protection: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub door_entity: Option<String>,
    #[serde(default = "default_door_release_delay_secs")]
    pub door_release_delay_secs: u64,
    #[serde(default)]
    pub allow_mic_override: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_on_open: Option<FocusTarget>,
    #[serde(default = "default_true")]
    pub restore_focus_on_close: bool,
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    // Notifications
    #[serde(default = "default_true")]
    pub notifications: bool,
    #[serde(default = "default_true")]
    pub notify_shortcut: bool,
    #[serde(default = "default_true")]
    pub notify_ha: bool,
    // Home Assistant entities
    #[serde(default = "default_true")]
    pub expose_mic_switch: bool,
    #[serde(default = "default_true")]
    pub expose_door_switch: bool,
    #[serde(default = "default_true")]
    pub expose_status_sensor: bool,
    #[serde(default = "default_true")]
    pub expose_plugin_switch: bool,
    // Tray / menu bar options
    #[serde(default = "default_true")]
    pub show_tray_item: bool,
    #[serde(default = "default_true")]
    pub show_tray_icon_state: bool,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            door_protection: true,
            door_entity: None,
            door_release_delay_secs: DEFAULT_DOOR_RELEASE_DELAY_SECS,
            allow_mic_override: false,
            focus_on_open: None,
            restore_focus_on_close: true,
            hotkey: DEFAULT_HOTKEY.to_owned(),
            notifications: true,
            notify_shortcut: true,
            notify_ha: true,
            expose_mic_switch: true,
            expose_door_switch: true,
            expose_status_sensor: true,
            expose_plugin_switch: true,
            show_tray_item: true,
            show_tray_icon_state: true,
        }
    }
}

impl PluginConfig {
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("config.toml");
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let mut cfg: Self = toml::from_str(&raw)?;
                cfg.door_release_delay_secs =
                    cfg.door_release_delay_secs.min(MAX_DOOR_RELEASE_DELAY_SECS);
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = data_dir.join("config.toml");
        let raw = toml::to_string_pretty(self)?;
        crate::atomic_file::replace(&path, raw.as_bytes())?;
        Ok(())
    }
}
