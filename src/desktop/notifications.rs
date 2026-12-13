#[cfg(target_os = "macos")]
#[path = "notifications/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "notifications/windows.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "notifications/linux.rs"]
mod platform;

#[cfg(target_os = "macos")]
pub use platform::NotificationSetup;
pub use platform::Notifications;
#[cfg(windows)]
pub use platform::unregister_com_server;

use super::indicator::{capture_names, mic_label};
use crate::{
    agent::{
        InboundNotification, MqttStatus, NotificationButton, RemoteActionEvent, RemoteActionKind,
        SHUTDOWN_COUNTDOWN_SECS, Status,
    },
    home_assistant::HaStatus,
    plugins::protocol::{PluginId, PluginNotifyAction},
    privacy::MicState,
};

const PLUGIN_NOTIFY_PREFIX: &str = "plugin:";

pub fn build_plugin_notification(
    plugin_id: &PluginId,
    notif_id: &str,
    title: String,
    message: String,
    sound: bool,
    actions: Vec<PluginNotifyAction>,
) -> InboundNotification {
    InboundNotification {
        id: format!("{PLUGIN_NOTIFY_PREFIX}{plugin_id}:{notif_id}"),
        title,
        subtitle: None,
        message,
        image_path: None,
        sound,
        actions: actions
            .into_iter()
            .take(4)
            .map(|a| NotificationButton {
                id: a.id,
                title: a.title,
                reply: false,
                placeholder: None,
            })
            .collect(),
    }
}

pub fn parse_plugin_notification_id(raw: &str) -> Option<(PluginId, String)> {
    let rest = raw.strip_prefix(PLUGIN_NOTIFY_PREFIX)?;
    let (plugin_raw, notif_id) = rest.split_once(':')?;
    let plugin_id = PluginId::parse(plugin_raw).ok()?;
    Some((plugin_id, notif_id.to_owned()))
}
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, fs, path::Path};

const PREFS_FILE: &str = "notifications.toml";
const LEGACY_OFF_FILE: &str = "notifications-off";
const MUTE_REPLACE_TAG: &str = "mic-state";
pub const MAX_STACKED_NOTIFICATIONS: usize = 20;

#[derive(Debug)]
pub(crate) struct NotificationStack<K> {
    ids: VecDeque<K>,
    limit: usize,
}

impl<K: PartialEq> NotificationStack<K> {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            ids: VecDeque::with_capacity(limit),
            limit,
        }
    }

    /// Record a stacked notification ID, moving an existing entry to the newest
    /// position. Returns the oldest evicted ID when the stack exceeds `limit`.
    pub(crate) fn push(&mut self, id: K) -> Option<K> {
        if let Some(pos) = self.ids.iter().position(|existing| existing == &id) {
            self.ids.remove(pos);
        }
        self.ids.push_back(id);
        (self.ids.len() > self.limit)
            .then(|| self.ids.pop_front())
            .flatten()
    }

    /// Pop the oldest ID when the stack is already at capacity (used on Linux
    /// to pass `--replace-id` to `notify-send`).
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn take_eviction_slot(&mut self) -> Option<K> {
        (self.ids.len() >= self.limit)
            .then(|| self.ids.pop_front())
            .flatten()
    }

    #[cfg(any(target_os = "macos", windows, test))]
    pub(crate) fn clear(&mut self) {
        self.ids.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationCategory {
    MicState,
    MicUse,
    CameraUse,
    DoorPrivacy,
    HaShortcuts,
    ConnectionHealth,
    RemoteActions,
    Plugins,
}

impl NotificationCategory {
    pub const ALL: [Self; 8] = [
        Self::MicState,
        Self::MicUse,
        Self::CameraUse,
        Self::DoorPrivacy,
        Self::HaShortcuts,
        Self::ConnectionHealth,
        Self::RemoteActions,
        Self::Plugins,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::MicState => "Microphone mute & unmute",
            Self::MicUse => "Microphone in use",
            Self::CameraUse => "Camera in use",
            Self::DoorPrivacy => "Door privacy & protection",
            Self::HaShortcuts => "Home Assistant shortcuts",
            Self::ConnectionHealth => "Connection & auth issues",
            Self::RemoteActions => "Remote commands & power",
            Self::Plugins => "Plugins",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::MicState => "Alert when microphones are muted or unmuted.",
            Self::MicUse => "Alert when an app uses your mic, including muted-mic warnings.",
            Self::CameraUse => "Alert when an app starts using your camera.",
            Self::DoorPrivacy => "Door auto-mute, restore, and HA-offline protection warnings.",
            Self::HaShortcuts => "Confirm or report errors for Home Assistant shortcut keys.",
            Self::ConnectionHealth => "Alert on HA/MQTT auth failures or disconnects.",
            Self::RemoteActions => "Show when Home Assistant triggers power or custom commands.",
            Self::Plugins => "Alerts and transfer prompts from installed plugins.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct NotificationPreferences {
    pub enabled: bool,
    pub mic_state: bool,
    pub mic_use: bool,
    pub camera_use: bool,
    pub door_privacy: bool,
    pub ha_shortcuts: bool,
    pub connection_health: bool,
    pub remote_actions: bool,
    pub plugins: bool,
    pub alert_sound: bool,
}

impl Default for NotificationPreferences {
    fn default() -> Self {
        Self {
            enabled: true,
            mic_state: true,
            mic_use: true,
            camera_use: true,
            door_privacy: true,
            ha_shortcuts: true,
            connection_health: true,
            remote_actions: false,
            plugins: true,
            alert_sound: false,
        }
    }
}

impl NotificationPreferences {
    pub fn get(self, category: NotificationCategory) -> bool {
        match category {
            NotificationCategory::MicState => self.mic_state,
            NotificationCategory::MicUse => self.mic_use,
            NotificationCategory::CameraUse => self.camera_use,
            NotificationCategory::DoorPrivacy => self.door_privacy,
            NotificationCategory::HaShortcuts => self.ha_shortcuts,
            NotificationCategory::ConnectionHealth => self.connection_health,
            NotificationCategory::RemoteActions => self.remote_actions,
            NotificationCategory::Plugins => self.plugins,
        }
    }

    pub fn set(&mut self, category: NotificationCategory, enabled: bool) {
        match category {
            NotificationCategory::MicState => self.mic_state = enabled,
            NotificationCategory::MicUse => self.mic_use = enabled,
            NotificationCategory::CameraUse => self.camera_use = enabled,
            NotificationCategory::DoorPrivacy => self.door_privacy = enabled,
            NotificationCategory::HaShortcuts => self.ha_shortcuts = enabled,
            NotificationCategory::ConnectionHealth => self.connection_health = enabled,
            NotificationCategory::RemoteActions => self.remote_actions = enabled,
            NotificationCategory::Plugins => self.plugins = enabled,
        }
    }

    pub fn allows(self, category: NotificationCategory) -> bool {
        self.enabled && self.get(category)
    }

    pub fn enabled_count(self) -> usize {
        NotificationCategory::ALL
            .into_iter()
            .filter(|&category| self.get(category))
            .count()
    }

    pub fn load(config_path: &Path) -> Result<Self> {
        let prefs_path = config_path.with_file_name(PREFS_FILE);
        match fs::read_to_string(&prefs_path) {
            Ok(raw) => Ok(toml::from_str(&raw)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let legacy_off = config_path.with_file_name(LEGACY_OFF_FILE);
                Ok(Self {
                    enabled: !legacy_off.exists(),
                    ..Self::default()
                })
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn save(self, config_path: &Path) -> Result<()> {
        let prefs_path = config_path.with_file_name(PREFS_FILE);
        crate::atomic_file::replace(&prefs_path, toml::to_string(&self)?.as_bytes())?;
        let legacy_off = config_path.with_file_name(LEGACY_OFF_FILE);
        match fs::remove_file(&legacy_off) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            result => result?,
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalIcon {
    Mic(MicState, bool),
    Camera,
    DoorPrivacy { locked: bool },
    Warning,
    Remote,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalAction {
    Unmute,
    CancelShutdown,
    OpenSettingsNetwork,
    OpenSettingsPrivacy,
}

impl LocalAction {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Unmute => "local-unmute",
            Self::CancelShutdown => "local-cancel-shutdown",
            Self::OpenSettingsNetwork => "local-open-network",
            Self::OpenSettingsPrivacy => "local-open-privacy",
        }
    }

    pub fn from_id(raw: &str) -> Option<Self> {
        match raw {
            "local-unmute" => Some(Self::Unmute),
            "local-cancel-shutdown" => Some(Self::CancelShutdown),
            "local-open-network" => Some(Self::OpenSettingsNetwork),
            "local-open-privacy" => Some(Self::OpenSettingsPrivacy),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalActionButton {
    pub action: LocalAction,
    pub title: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalNotification {
    pub category: NotificationCategory,
    /// Fixed replacement tag (<= 16 ASCII chars for Windows Toast) for mute/unmute
    /// alerts that should replace the previous one; `None` stacks up to
    /// `MAX_STACKED_NOTIFICATIONS`.
    pub replace_tag: Option<&'static str>,
    pub title: &'static str,
    pub message: String,
    pub icon: LocalIcon,
    pub sound: bool,
    pub action: Option<LocalActionButton>,
}

impl LocalNotification {
    pub fn test(status: &Status) -> Self {
        Self {
            category: NotificationCategory::MicState,
            replace_tag: None,
            title: "HexaAgent",
            message: "Test notification from HexaAgent".into(),
            icon: LocalIcon::Mic(status.mic, status.capture_active),
            sound: false,
            action: None,
        }
    }
}

#[derive(Default)]
pub struct NotificationTracker {
    notified_door_offline: bool,
    notified_ha_issue: Option<HaStatus>,
    notified_mqtt_issue: Option<MqttStatus>,
    suppress_next_mic_state: Option<MicState>,
}

impl NotificationTracker {
    pub fn on_status(
        &mut self,
        previous: Option<&Status>,
        current: &Status,
        prefs: NotificationPreferences,
    ) -> Vec<LocalNotification> {
        let Some(previous) = previous else {
            return Vec::new();
        };
        if previous.suspended || current.suspended {
            self.suppress_next_mic_state = None;
            return Vec::new();
        }

        let mut alerts = Vec::new();
        let mut door_handled_mic = false;

        // 1. Door privacy transitions (auto-mute, restore, temporary override, HA-offline pause)
        let door_offline_now = current.door_protection && current.ha_offline;
        let door_offline_prev = previous.door_protection && previous.ha_offline;
        let mut door_offline_alerted = false;

        if door_offline_now
            && !door_offline_prev
            && (previous.fresh || previous.ha == HaStatus::Connected)
        {
            self.notified_door_offline = true;
            door_offline_alerted = true;
            if prefs.allows(NotificationCategory::DoorPrivacy) {
                alerts.push(LocalNotification {
                    category: NotificationCategory::DoorPrivacy,
                    replace_tag: None,
                    title: "HexaAgent",
                    message: "Door privacy paused — Home Assistant offline".into(),
                    icon: LocalIcon::Warning,
                    sound: prefs.alert_sound,
                    action: Some(LocalActionButton {
                        action: LocalAction::OpenSettingsNetwork,
                        title: "Open Settings",
                    }),
                });
            }
        } else if !door_offline_now
            && self.notified_door_offline
            && current.door_protection
            && current.fresh
        {
            self.notified_door_offline = false;
            if prefs.allows(NotificationCategory::DoorPrivacy) {
                alerts.push(LocalNotification {
                    category: NotificationCategory::DoorPrivacy,
                    replace_tag: None,
                    title: "HexaAgent",
                    message: "Door privacy resumed — Home Assistant reconnected".into(),
                    icon: LocalIcon::DoorPrivacy {
                        locked: current.locked,
                    },
                    sound: false,
                    action: None,
                });
            }
        } else if !current.door_protection {
            self.notified_door_offline = false;
        }

        let valid_mic_prev = !matches!(previous.mic, MicState::Unknown | MicState::Error);
        if valid_mic_prev && current.door_protection && !current.ha_offline {
            let door_just_opened = current.door_open && !previous.door_open;
            let door_just_restored = !current.locked
                && previous.locked
                && !current.door_open
                && !current.mic_released
                && current.mic == MicState::Enabled
                && previous.mic == MicState::Muted;
            let temp_override_just_used = current.door_open
                && current.mic_released
                && !previous.mic_released
                && current.mic == MicState::Enabled;

            if door_just_opened && current.mic == MicState::Muted {
                if previous.mic != MicState::Muted {
                    door_handled_mic = true;
                }
                if prefs.allows(NotificationCategory::DoorPrivacy) {
                    let action = (current.allow_mic_override && current.can_unmute()).then_some(
                        LocalActionButton {
                            action: LocalAction::Unmute,
                            title: "Unmute temporarily",
                        },
                    );
                    alerts.push(LocalNotification {
                        category: NotificationCategory::DoorPrivacy,
                        replace_tag: None,
                        title: "HexaAgent",
                        message: "Door opened — microphones muted".into(),
                        icon: LocalIcon::DoorPrivacy { locked: true },
                        sound: false,
                        action,
                    });
                }
            } else if door_just_restored {
                door_handled_mic = true;
                if prefs.allows(NotificationCategory::DoorPrivacy) {
                    alerts.push(LocalNotification {
                        category: NotificationCategory::DoorPrivacy,
                        replace_tag: None,
                        title: "HexaAgent",
                        message: "Door closed — microphones restored".into(),
                        icon: LocalIcon::DoorPrivacy { locked: false },
                        sound: false,
                        action: None,
                    });
                }
            } else if temp_override_just_used {
                door_handled_mic = true;
                if prefs.allows(NotificationCategory::DoorPrivacy) {
                    alerts.push(LocalNotification {
                        category: NotificationCategory::DoorPrivacy,
                        replace_tag: None,
                        title: "HexaAgent",
                        message: "Microphones unmuted temporarily while door is open".into(),
                        icon: LocalIcon::DoorPrivacy { locked: false },
                        sound: false,
                        action: None,
                    });
                }
            }
        }

        // 2. Mic state change (mute / unmute / mixed / error)
        if valid_mic_prev && current.mic != previous.mic {
            let suppressed_by_remote = self.suppress_next_mic_state == Some(current.mic);
            self.suppress_next_mic_state = None;
            let suppressed_by_door =
                door_handled_mic && prefs.allows(NotificationCategory::DoorPrivacy);
            if !suppressed_by_door
                && !suppressed_by_remote
                && prefs.allows(NotificationCategory::MicState)
            {
                let label = match current.mic {
                    MicState::Enabled => "Microphones unmuted",
                    other => mic_label(other),
                };
                alerts.push(LocalNotification {
                    category: NotificationCategory::MicState,
                    replace_tag: Some(MUTE_REPLACE_TAG),
                    title: "HexaAgent",
                    message: label.into(),
                    icon: LocalIcon::Mic(current.mic, current.capture_active),
                    sound: false,
                    action: None,
                });
            }
        }

        // 3. Mic in use (including muted-mic warning with one-click Unmute)
        if valid_mic_prev
            && current.capture_active
            && !previous.capture_active
            && prefs.allows(NotificationCategory::MicUse)
        {
            let names = capture_names(&current.capture);
            if current.mic == MicState::Muted {
                let subject = if names.is_empty() || names == "Unknown app" {
                    "An app is".to_owned()
                } else {
                    format!("{names} is")
                };
                let action = current.can_unmute().then_some(LocalActionButton {
                    action: LocalAction::Unmute,
                    title: if current.door_open
                        && current.door_protection
                        && current.allow_mic_override
                    {
                        "Unmute temporarily"
                    } else {
                        "Unmute"
                    },
                });
                alerts.push(LocalNotification {
                    category: NotificationCategory::MicUse,
                    replace_tag: None,
                    title: "HexaAgent",
                    message: format!("{subject} using your mic — microphones are muted"),
                    icon: LocalIcon::Mic(current.mic, true),
                    sound: prefs.alert_sound,
                    action,
                });
            } else {
                alerts.push(LocalNotification {
                    category: NotificationCategory::MicUse,
                    replace_tag: None,
                    title: "HexaAgent",
                    message: format!("Microphone in use by {names}"),
                    icon: LocalIcon::Mic(current.mic, true),
                    sound: false,
                    action: None,
                });
            }
        }

        // 4. Camera in use
        if current.camera.in_use() == Some(true)
            && previous.camera.in_use() != Some(true)
            && prefs.allows(NotificationCategory::CameraUse)
        {
            alerts.push(LocalNotification {
                category: NotificationCategory::CameraUse,
                replace_tag: None,
                title: "HexaAgent",
                message: format!("Camera in use by {}", capture_names(&current.camera)),
                icon: LocalIcon::Camera,
                sound: prefs.alert_sound,
                action: None,
            });
        }

        // 5. Connection & authentication health (debounced per issue; recovery only if alerted)
        self.check_ha_health(previous, current, prefs, door_offline_alerted, &mut alerts);
        self.check_mqtt_health(previous, current, prefs, &mut alerts);

        alerts
    }

    fn check_ha_health(
        &mut self,
        previous: &Status,
        current: &Status,
        prefs: NotificationPreferences,
        door_offline_alerted: bool,
        alerts: &mut Vec<LocalNotification>,
    ) {
        if current.ha == previous.ha {
            return;
        }
        match current.ha {
            HaStatus::AuthenticationFailed => {
                if self.notified_ha_issue != Some(HaStatus::AuthenticationFailed) {
                    self.notified_ha_issue = Some(HaStatus::AuthenticationFailed);
                    if prefs.allows(NotificationCategory::ConnectionHealth) {
                        alerts.push(LocalNotification {
                            category: NotificationCategory::ConnectionHealth,
                            replace_tag: None,
                            title: "HexaAgent",
                            message: "Home Assistant authentication failed — check your token"
                                .into(),
                            icon: LocalIcon::Warning,
                            sound: prefs.alert_sound,
                            action: Some(LocalActionButton {
                                action: LocalAction::OpenSettingsNetwork,
                                title: "Open Settings",
                            }),
                        });
                    }
                }
            }
            HaStatus::Offline if previous.ha == HaStatus::Connected => {
                if !door_offline_alerted && self.notified_ha_issue != Some(HaStatus::Offline) {
                    self.notified_ha_issue = Some(HaStatus::Offline);
                    if prefs.allows(NotificationCategory::ConnectionHealth) {
                        alerts.push(LocalNotification {
                            category: NotificationCategory::ConnectionHealth,
                            replace_tag: None,
                            title: "HexaAgent",
                            message: "Home Assistant connection lost".into(),
                            icon: LocalIcon::Warning,
                            sound: prefs.alert_sound,
                            action: Some(LocalActionButton {
                                action: LocalAction::OpenSettingsNetwork,
                                title: "Open Settings",
                            }),
                        });
                    }
                }
            }
            HaStatus::Connected => {
                if self.notified_ha_issue.take().is_some()
                    && prefs.allows(NotificationCategory::ConnectionHealth)
                {
                    alerts.push(LocalNotification {
                        category: NotificationCategory::ConnectionHealth,
                        replace_tag: None,
                        title: "HexaAgent",
                        message: "Home Assistant reconnected".into(),
                        icon: LocalIcon::Remote,
                        sound: false,
                        action: None,
                    });
                }
            }
            HaStatus::NotConfigured => {
                self.notified_ha_issue = None;
            }
            _ => {}
        }
    }

    fn check_mqtt_health(
        &mut self,
        previous: &Status,
        current: &Status,
        prefs: NotificationPreferences,
        alerts: &mut Vec<LocalNotification>,
    ) {
        if current.mqtt == previous.mqtt {
            return;
        }
        match current.mqtt {
            MqttStatus::ConnectionFailed | MqttStatus::SubscriptionFailed => {
                if self.notified_mqtt_issue != Some(current.mqtt) {
                    self.notified_mqtt_issue = Some(current.mqtt);
                    if prefs.allows(NotificationCategory::ConnectionHealth) {
                        let message = match current.mqtt {
                            MqttStatus::ConnectionFailed => {
                                "MQTT authentication or connection failed"
                            }
                            MqttStatus::SubscriptionFailed => {
                                "MQTT topic subscription denied — check broker ACLs"
                            }
                            _ => unreachable!(),
                        };
                        alerts.push(LocalNotification {
                            category: NotificationCategory::ConnectionHealth,
                            replace_tag: None,
                            title: "HexaAgent",
                            message: message.into(),
                            icon: LocalIcon::Warning,
                            sound: prefs.alert_sound,
                            action: Some(LocalActionButton {
                                action: LocalAction::OpenSettingsNetwork,
                                title: "Open Settings",
                            }),
                        });
                    }
                }
            }
            MqttStatus::Unreachable if previous.mqtt == MqttStatus::Connected => {
                if self.notified_mqtt_issue != Some(MqttStatus::Unreachable) {
                    self.notified_mqtt_issue = Some(MqttStatus::Unreachable);
                    if prefs.allows(NotificationCategory::ConnectionHealth) {
                        alerts.push(LocalNotification {
                            category: NotificationCategory::ConnectionHealth,
                            replace_tag: None,
                            title: "HexaAgent",
                            message: "MQTT broker unreachable".into(),
                            icon: LocalIcon::Warning,
                            sound: prefs.alert_sound,
                            action: Some(LocalActionButton {
                                action: LocalAction::OpenSettingsNetwork,
                                title: "Open Settings",
                            }),
                        });
                    }
                }
            }
            MqttStatus::Connected => {
                if self.notified_mqtt_issue.take().is_some()
                    && prefs.allows(NotificationCategory::ConnectionHealth)
                {
                    alerts.push(LocalNotification {
                        category: NotificationCategory::ConnectionHealth,
                        replace_tag: None,
                        title: "HexaAgent",
                        message: "MQTT reconnected".into(),
                        icon: LocalIcon::Remote,
                        sound: false,
                        action: None,
                    });
                }
            }
            MqttStatus::NotConfigured => {
                self.notified_mqtt_issue = None;
            }
            _ => {}
        }
    }

    pub fn on_ha_shortcut(
        &self,
        message: &str,
        prefs: NotificationPreferences,
    ) -> Option<LocalNotification> {
        if !prefs.allows(NotificationCategory::HaShortcuts) {
            return None;
        }
        Some(LocalNotification {
            category: NotificationCategory::HaShortcuts,
            replace_tag: None,
            title: "HexaAgent",
            message: message.to_owned(),
            icon: LocalIcon::Remote,
            sound: false,
            action: None,
        })
    }

    pub fn on_remote_action(
        &mut self,
        event: &RemoteActionEvent,
        prefs: NotificationPreferences,
    ) -> Option<LocalNotification> {
        match &event.kind {
            // Shutdown countdown is always shown once for the full window so the user can click Cancel.
            RemoteActionKind::ShutdownCountdown(seconds) => {
                return Some(LocalNotification {
                    category: NotificationCategory::RemoteActions,
                    replace_tag: None,
                    title: "HexaAgent",
                    message: format!("Shutting down in {seconds}s"),
                    icon: LocalIcon::Warning,
                    sound: *seconds == SHUTDOWN_COUNTDOWN_SECS && prefs.alert_sound,
                    action: Some(LocalActionButton {
                        action: LocalAction::CancelShutdown,
                        title: "Cancel",
                    }),
                });
            }
            RemoteActionKind::ShutdownCancelled => {
                return Some(LocalNotification {
                    category: NotificationCategory::RemoteActions,
                    replace_tag: None,
                    title: "HexaAgent",
                    message: "Shutdown cancelled".into(),
                    icon: LocalIcon::Remote,
                    sound: false,
                    action: None,
                });
            }
            RemoteActionKind::Power("Shutdown") if event.failed => {
                return Some(LocalNotification {
                    category: NotificationCategory::RemoteActions,
                    replace_tag: None,
                    title: "HexaAgent",
                    message: "Remote Shutdown failed".into(),
                    icon: LocalIcon::Warning,
                    sound: prefs.alert_sound,
                    action: None,
                });
            }
            _ => {}
        }
        if !prefs.allows(NotificationCategory::RemoteActions) {
            return None;
        }
        match &event.kind {
            RemoteActionKind::MicMute => {
                self.suppress_next_mic_state = Some(MicState::Muted);
                Some(LocalNotification {
                    category: NotificationCategory::RemoteActions,
                    replace_tag: Some(MUTE_REPLACE_TAG),
                    title: "HexaAgent",
                    message: "Home Assistant muted microphones".into(),
                    icon: LocalIcon::Mic(MicState::Muted, false),
                    sound: false,
                    action: None,
                })
            }
            RemoteActionKind::MicUnmute => {
                self.suppress_next_mic_state = Some(MicState::Enabled);
                Some(LocalNotification {
                    category: NotificationCategory::RemoteActions,
                    replace_tag: Some(MUTE_REPLACE_TAG),
                    title: "HexaAgent",
                    message: "Home Assistant unmuted microphones".into(),
                    icon: LocalIcon::Mic(MicState::Enabled, false),
                    sound: false,
                    action: None,
                })
            }
            RemoteActionKind::Power(label) => Some(LocalNotification {
                category: NotificationCategory::RemoteActions,
                replace_tag: None,
                title: "HexaAgent",
                message: if event.failed {
                    format!("Remote {label} failed")
                } else {
                    format!("Home Assistant triggered {label}")
                },
                icon: if event.failed {
                    LocalIcon::Warning
                } else {
                    LocalIcon::Remote
                },
                sound: event.failed && prefs.alert_sound,
                action: None,
            }),
            RemoteActionKind::CustomCommand(name) => Some(LocalNotification {
                category: NotificationCategory::RemoteActions,
                replace_tag: None,
                title: "HexaAgent",
                message: if event.failed {
                    format!("Remote command '{name}' failed")
                } else {
                    format!("Home Assistant ran '{name}'")
                },
                icon: if event.failed {
                    LocalIcon::Warning
                } else {
                    LocalIcon::Remote
                },
                sound: event.failed && prefs.alert_sound,
                action: None,
            }),
            RemoteActionKind::ShutdownCountdown(_) | RemoteActionKind::ShutdownCancelled => {
                unreachable!()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Capture;

    fn capture_with(app: Option<&str>) -> Capture {
        Capture {
            clients: [app.map(str::to_owned)].into_iter().collect(),
            complete: true,
        }
    }

    fn idle_status() -> Status {
        Status {
            mic: MicState::Enabled,
            capture: Capture {
                clients: Default::default(),
                complete: true,
            },
            camera: Capture {
                clients: Default::default(),
                complete: true,
            },
            mqtt: MqttStatus::Connected,
            ha: HaStatus::Connected,
            door_protection: false,
            fresh: true,
            ..Status::default()
        }
    }

    #[test]
    fn mute_replace_tag_fits_windows_toast_limit() {
        assert!(!MUTE_REPLACE_TAG.is_empty() && MUTE_REPLACE_TAG.len() <= 16);
    }

    #[test]
    fn only_mute_notifications_set_replace_tag() {
        let mut tracker = NotificationTracker::default();
        let prefs = NotificationPreferences {
            remote_actions: true,
            ..Default::default()
        };
        let idle = idle_status();

        assert_eq!(LocalNotification::test(&idle).replace_tag, None);
        assert_eq!(
            tracker
                .on_ha_shortcut("Toggled lamp", prefs)
                .unwrap()
                .replace_tag,
            None
        );
        for kind in [
            RemoteActionKind::Power("Lock"),
            RemoteActionKind::CustomCommand("backup".into()),
            RemoteActionKind::ShutdownCountdown(5),
            RemoteActionKind::ShutdownCancelled,
        ] {
            let alert = tracker
                .on_remote_action(
                    &RemoteActionEvent {
                        kind,
                        failed: false,
                    },
                    prefs,
                )
                .unwrap();
            assert_eq!(alert.replace_tag, None);
        }
        for kind in [RemoteActionKind::MicMute, RemoteActionKind::MicUnmute] {
            let alert = tracker
                .on_remote_action(
                    &RemoteActionEvent {
                        kind,
                        failed: false,
                    },
                    prefs,
                )
                .unwrap();
            assert_eq!(alert.replace_tag, Some(MUTE_REPLACE_TAG));
        }
    }

    #[test]
    fn notification_stack_caps_at_limit_and_refreshes_duplicates() {
        let mut stack = NotificationStack::new(MAX_STACKED_NOTIFICATIONS);
        for i in 1..=MAX_STACKED_NOTIFICATIONS {
            assert_eq!(stack.push(i), None);
        }
        // Re-pushing an existing ID refreshes it without evicting.
        assert_eq!(stack.push(1), None);
        // Pushing a 21st distinct ID evicts the oldest remaining (2).
        assert_eq!(stack.push(MAX_STACKED_NOTIFICATIONS + 1), Some(2));
        // Linux slot helper pops oldest when at capacity, None below capacity.
        assert_eq!(stack.take_eviction_slot(), Some(3));
        assert_eq!(stack.take_eviction_slot(), None);
        stack.clear();
        assert_eq!(stack.push(99), None);
    }

    #[test]
    fn preferences_migrate_legacy_off_marker_and_roundtrip() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "hexa-notif-prefs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let cfg = dir.join("config.toml");

        // Fresh directory defaults to enabled.
        let defaults = NotificationPreferences::load(&cfg)?;
        assert!(defaults.enabled);
        assert!(defaults.mic_state);
        assert!(!defaults.remote_actions);

        // Legacy notifications-off disables master toggle.
        fs::write(dir.join(LEGACY_OFF_FILE), b"off\n")?;
        let migrated = NotificationPreferences::load(&cfg)?;
        assert!(!migrated.enabled);

        // Saving persists notifications.toml and removes legacy marker.
        let mut updated = migrated;
        updated.enabled = true;
        updated.camera_use = false;
        updated.remote_actions = true;
        updated.alert_sound = true;
        updated.save(&cfg)?;
        assert!(!dir.join(LEGACY_OFF_FILE).exists());
        assert_eq!(NotificationPreferences::load(&cfg)?, updated);

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn mic_state_capture_and_muted_mic_warning_work() {
        let mut tracker = NotificationTracker::default();
        let prefs = NotificationPreferences {
            alert_sound: true,
            ..Default::default()
        };
        let enabled = idle_status();
        let muted = Status {
            mic: MicState::Muted,
            ..enabled.clone()
        };
        let capture = Status {
            capture_active: true,
            capture: capture_with(Some("Zoom")),
            ..enabled.clone()
        };
        let muted_capture = Status {
            mic: MicState::Muted,
            capture_active: true,
            capture: capture_with(Some("Zoom")),
            ..enabled.clone()
        };

        assert!(tracker.on_status(None, &enabled, prefs).is_empty());
        assert!(
            tracker
                .on_status(Some(&enabled), &enabled, prefs)
                .is_empty()
        );

        let alerts = tracker.on_status(Some(&enabled), &capture, prefs);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].message, "Microphone in use by Zoom");
        assert!(!alerts[0].sound);
        assert_eq!(alerts[0].action, None);

        let alerts = tracker.on_status(Some(&muted), &muted_capture, prefs);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].category, NotificationCategory::MicUse);
        assert_eq!(
            alerts[0].message,
            "Zoom is using your mic — microphones are muted"
        );
        assert!(alerts[0].sound);
        assert_eq!(
            alerts[0].action,
            Some(LocalActionButton {
                action: LocalAction::Unmute,
                title: "Unmute",
            })
        );

        let alerts = tracker.on_status(Some(&enabled), &muted, prefs);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].message, "Microphones muted");
        assert_eq!(alerts[0].replace_tag, Some(MUTE_REPLACE_TAG));
    }

    #[test]
    fn simultaneous_mic_and_camera_transitions_emit_both_alerts() {
        let mut tracker = NotificationTracker::default();
        let prefs = NotificationPreferences::default();
        let idle = idle_status();
        let both = Status {
            capture_active: true,
            capture: capture_with(Some("Meet")),
            camera: capture_with(Some("Meet")),
            ..idle.clone()
        };
        let alerts = tracker.on_status(Some(&idle), &both, prefs);
        assert_eq!(alerts.len(), 2);
        assert_eq!(alerts[0].replace_tag, None);
        assert_eq!(alerts[1].replace_tag, None);
        assert_eq!(alerts[1].message, "Camera in use by Meet");
        assert_eq!(alerts[1].icon, LocalIcon::Camera);
    }

    #[test]
    fn door_privacy_replaces_generic_mic_alert_and_warns_when_ha_drops() {
        let mut tracker = NotificationTracker::default();
        let prefs = NotificationPreferences {
            alert_sound: true,
            ..Default::default()
        };
        let armed = Status {
            door_protection: true,
            allow_mic_override: true,
            ..idle_status()
        };
        let opened = Status {
            door_open: true,
            locked: true,
            mic: MicState::Muted,
            ..armed.clone()
        };
        let alerts = tracker.on_status(Some(&armed), &opened, prefs);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].category, NotificationCategory::DoorPrivacy);
        assert_eq!(alerts[0].message, "Door opened — microphones muted");
        assert_eq!(
            alerts[0].action,
            Some(LocalActionButton {
                action: LocalAction::Unmute,
                title: "Unmute temporarily",
            })
        );

        let restored = Status {
            door_open: false,
            locked: false,
            mic: MicState::Enabled,
            ..opened.clone()
        };
        let alerts = tracker.on_status(Some(&opened), &restored, prefs);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].message, "Door closed — microphones restored");

        // HA drops while door protection is active -> single door-privacy pause warning (no duplicate HA offline)
        let offline = Status {
            ha_offline: true,
            ha: HaStatus::Offline,
            ..armed.clone()
        };
        let alerts = tracker.on_status(Some(&armed), &offline, prefs);
        assert_eq!(alerts.len(), 1);
        assert_eq!(
            alerts[0].message,
            "Door privacy paused — Home Assistant offline"
        );
        assert!(alerts[0].sound);

        // HA returns -> door privacy resumed
        let resumed = Status {
            ha_offline: false,
            ha: HaStatus::Connected,
            fresh: true,
            ..offline.clone()
        };
        let alerts = tracker.on_status(Some(&offline), &resumed, prefs);
        assert_eq!(alerts.len(), 1);
        assert_eq!(
            alerts[0].message,
            "Door privacy resumed — Home Assistant reconnected"
        );
    }

    #[test]
    fn connection_health_alerts_once_and_notifies_on_recovery() {
        let mut tracker = NotificationTracker::default();
        let prefs = NotificationPreferences::default();
        let ok = idle_status();
        let auth_bad = Status {
            ha: HaStatus::AuthenticationFailed,
            ..ok.clone()
        };
        let alerts = tracker.on_status(Some(&ok), &auth_bad, prefs);
        assert_eq!(alerts.len(), 1);
        assert!(alerts[0].message.contains("authentication failed"));
        assert!(
            tracker
                .on_status(Some(&auth_bad), &auth_bad, prefs)
                .is_empty()
        );

        let recovered = tracker.on_status(Some(&auth_bad), &ok, prefs);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].message, "Home Assistant reconnected");

        // Startup Connecting -> Unreachable does NOT fire (wasn't connected yet)
        let connecting = Status {
            mqtt: MqttStatus::Connecting,
            ..ok.clone()
        };
        let unreachable = Status {
            mqtt: MqttStatus::Unreachable,
            ..ok.clone()
        };
        assert!(
            tracker
                .on_status(Some(&connecting), &unreachable, prefs)
                .is_empty()
        );

        // Connected -> Unreachable DOES fire, and Connected recovers
        let alerts = tracker.on_status(Some(&ok), &unreachable, prefs);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].message, "MQTT broker unreachable");
        let recovered = tracker.on_status(Some(&unreachable), &ok, prefs);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].message, "MQTT reconnected");
    }

    #[test]
    fn remote_mic_toggle_suppresses_duplicate_generic_mic_state_alert() {
        let mut tracker = NotificationTracker::default();
        let prefs = NotificationPreferences {
            remote_actions: true,
            ..Default::default()
        };
        let enabled = idle_status();
        let muted = Status {
            mic: MicState::Muted,
            ..enabled.clone()
        };

        let remote = tracker
            .on_remote_action(
                &RemoteActionEvent {
                    kind: RemoteActionKind::MicMute,
                    failed: false,
                },
                prefs,
            )
            .unwrap();
        assert_eq!(remote.message, "Home Assistant muted microphones");
        assert_eq!(remote.replace_tag, Some(MUTE_REPLACE_TAG));
        // Immediately following status tick with MicState::Muted is suppressed.
        assert!(tracker.on_status(Some(&enabled), &muted, prefs).is_empty());
        // Subsequent local unmute still fires normally.
        let unmute = tracker.on_status(Some(&muted), &enabled, prefs);
        assert_eq!(unmute.len(), 1);
        assert_eq!(unmute[0].message, "Microphones unmuted");
        assert_eq!(unmute[0].replace_tag, Some(MUTE_REPLACE_TAG));
    }

    #[test]
    fn suppresses_all_status_alerts_across_suspend_boundary() {
        let mut tracker = NotificationTracker::default();
        let prefs = NotificationPreferences::default();
        let active = idle_status();
        let suspended = Status {
            suspended: true,
            mic: MicState::Muted,
            ..active.clone()
        };
        assert!(
            tracker
                .on_status(Some(&active), &suspended, prefs)
                .is_empty()
        );
        assert!(
            tracker
                .on_status(Some(&suspended), &active, prefs)
                .is_empty()
        );
    }

    #[test]
    fn shutdown_countdown_and_cancel_notifications_always_show_with_cancel_button() {
        let mut tracker = NotificationTracker::default();
        // Default prefs have remote_actions = false; shutdown countdown must still appear.
        let prefs = NotificationPreferences {
            alert_sound: true,
            ..Default::default()
        };
        assert!(!prefs.remote_actions);
        assert_eq!(
            LocalAction::from_id(LocalAction::CancelShutdown.id()),
            Some(LocalAction::CancelShutdown)
        );

        let five = tracker
            .on_remote_action(
                &RemoteActionEvent {
                    kind: RemoteActionKind::ShutdownCountdown(5),
                    failed: false,
                },
                prefs,
            )
            .unwrap();
        assert_eq!(five.replace_tag, None);
        assert_eq!(five.message, "Shutting down in 5s");
        assert!(five.sound);
        assert_eq!(
            five.action,
            Some(LocalActionButton {
                action: LocalAction::CancelShutdown,
                title: "Cancel",
            })
        );

        let cancelled = tracker
            .on_remote_action(
                &RemoteActionEvent {
                    kind: RemoteActionKind::ShutdownCancelled,
                    failed: false,
                },
                prefs,
            )
            .unwrap();
        assert_eq!(cancelled.replace_tag, None);
        assert_eq!(cancelled.message, "Shutdown cancelled");
        assert!(!cancelled.sound);
        assert_eq!(cancelled.action, None);

        let failed = tracker
            .on_remote_action(
                &RemoteActionEvent {
                    kind: RemoteActionKind::Power("Shutdown"),
                    failed: true,
                },
                prefs,
            )
            .unwrap();
        assert_eq!(failed.replace_tag, None);
        assert_eq!(failed.message, "Remote Shutdown failed");
        assert!(failed.sound);
        assert_eq!(failed.action, None);
    }
}
