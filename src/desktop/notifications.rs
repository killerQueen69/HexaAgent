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
pub(crate) use platform::{save_shortcut, shortcut_target, unregister_com_server};

use super::indicator::capture_names;
use crate::{
    agent::{
        InboundNotification, MqttStatus, NotificationButton, RemoteActionEvent, RemoteActionKind,
        SHUTDOWN_COUNTDOWN_SECS, Status,
    },
    home_assistant::HaStatus,
    plugins::protocol::{PluginId, PluginNotifyAction},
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
    #[allow(dead_code)]
    pub(crate) fn take_eviction_slot(&mut self) -> Option<K> {
        (self.ids.len() >= self.limit)
            .then(|| self.ids.pop_front())
            .flatten()
    }

    #[cfg(any(target_os = "macos", windows))]
    pub(crate) fn clear(&mut self) {
        self.ids.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationCategory {
    MicUse,
    CameraUse,
    HaShortcuts,
    ConnectionHealth,
    RemoteActions,
    Plugins,
}

impl NotificationCategory {
    pub const ALL: [Self; 6] = [
        Self::MicUse,
        Self::CameraUse,
        Self::HaShortcuts,
        Self::ConnectionHealth,
        Self::RemoteActions,
        Self::Plugins,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::MicUse => "Microphone in use",
            Self::CameraUse => "Camera in use",
            Self::HaShortcuts => "Home Assistant shortcuts",
            Self::ConnectionHealth => "Connection & auth issues",
            Self::RemoteActions => "Remote commands & power",
            Self::Plugins => "Plugins",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::MicUse => "Alert when an app starts using your microphone.",
            Self::CameraUse => "Alert when an app starts using your camera.",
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
    pub mic_use: bool,
    pub camera_use: bool,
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
            mic_use: true,
            camera_use: true,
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
            NotificationCategory::MicUse => self.mic_use,
            NotificationCategory::CameraUse => self.camera_use,
            NotificationCategory::HaShortcuts => self.ha_shortcuts,
            NotificationCategory::ConnectionHealth => self.connection_health,
            NotificationCategory::RemoteActions => self.remote_actions,
            NotificationCategory::Plugins => self.plugins,
        }
    }

    pub fn set(&mut self, category: NotificationCategory, enabled: bool) {
        match category {
            NotificationCategory::MicUse => self.mic_use = enabled,
            NotificationCategory::CameraUse => self.camera_use = enabled,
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
    MicUse,
    Camera,
    Warning,
    Remote,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalAction {
    CancelShutdown,
    OpenSettingsNetwork,
}

impl LocalAction {
    pub const fn id(self) -> &'static str {
        match self {
            Self::CancelShutdown => "local-cancel-shutdown",
            Self::OpenSettingsNetwork => "local-open-network",
        }
    }

    pub fn from_id(raw: &str) -> Option<Self> {
        match raw {
            "local-cancel-shutdown" => Some(Self::CancelShutdown),
            "local-open-network" => Some(Self::OpenSettingsNetwork),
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
    pub fn test(_status: &Status) -> Self {
        Self {
            category: NotificationCategory::MicUse,
            replace_tag: None,
            title: "HexaAgent",
            message: "Test notification from HexaAgent".into(),
            icon: LocalIcon::Remote,
            sound: false,
            action: None,
        }
    }
}

#[derive(Default)]
pub struct NotificationTracker {
    notified_ha_issue: Option<HaStatus>,
    notified_mqtt_issue: Option<MqttStatus>,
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
            return Vec::new();
        }

        let mut alerts = Vec::new();

        // 1. Mic in use
        if current.capture.in_use() == Some(true)
            && previous.capture.in_use() != Some(true)
            && prefs.allows(NotificationCategory::MicUse)
        {
            alerts.push(LocalNotification {
                category: NotificationCategory::MicUse,
                replace_tag: None,
                title: "HexaAgent",
                message: format!("Microphone in use by {}", capture_names(&current.capture)),
                icon: LocalIcon::MicUse,
                sound: false,
                action: None,
            });
        }

        // 2. Camera in use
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

        // 3. Connection & authentication health
        self.check_ha_health(previous, current, prefs, &mut alerts);
        self.check_mqtt_health(previous, current, prefs, &mut alerts);

        alerts
    }

    fn check_ha_health(
        &mut self,
        previous: &Status,
        current: &Status,
        prefs: NotificationPreferences,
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
                if self.notified_ha_issue != Some(HaStatus::Offline) {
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
            clients: [app.map(str::to_owned)].into(),
            complete: true,
        }
    }

    fn idle_status() -> Status {
        Status {
            mqtt: MqttStatus::Connected,
            ha: HaStatus::Connected,
            ..Status::default()
        }
    }

    #[test]
    fn notification_stack_caps_at_limit_and_refreshes_duplicates() {
        let mut stack = NotificationStack::<String>::new(3);
        assert_eq!(stack.push("a".into()), None);
        assert_eq!(stack.push("b".into()), None);
        assert_eq!(stack.push("c".into()), None);
        assert_eq!(stack.push("b".into()), None);
        assert_eq!(stack.push("d".into()), Some("a".into()));
        assert_eq!(stack.push("e".into()), Some("c".into()));
    }

    #[test]
    fn simultaneous_mic_and_camera_transitions_emit_both_alerts() {
        let mut tracker = NotificationTracker::default();
        let prefs = NotificationPreferences::default();
        let idle = idle_status();
        let both = Status {
            capture: capture_with(Some("Zoom")),
            camera: capture_with(Some("Zoom")),
            ..idle.clone()
        };
        let alerts = tracker.on_status(Some(&idle), &both, prefs);
        assert_eq!(alerts.len(), 2);
        assert_eq!(alerts[0].category, NotificationCategory::MicUse);
        assert_eq!(alerts[0].icon, LocalIcon::MicUse);
        assert_eq!(alerts[1].category, NotificationCategory::CameraUse);
        assert_eq!(alerts[1].icon, LocalIcon::Camera);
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

        let alerts = tracker.on_status(Some(&ok), &unreachable, prefs);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].message, "MQTT broker unreachable");
        let recovered = tracker.on_status(Some(&unreachable), &ok, prefs);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].message, "MQTT reconnected");
    }

    #[test]
    fn suppresses_all_status_alerts_across_suspend_boundary() {
        let mut tracker = NotificationTracker::default();
        let prefs = NotificationPreferences::default();
        let active = idle_status();
        let suspended = Status {
            suspended: true,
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
        let prefs = NotificationPreferences {
            alert_sound: true,
            ..Default::default()
        };
        let five = tracker
            .on_remote_action(
                &RemoteActionEvent {
                    kind: RemoteActionKind::ShutdownCountdown(5),
                    failed: false,
                },
                prefs,
            )
            .unwrap();
        assert_eq!(five.message, "Shutting down in 5s");
        assert!(five.sound);
        assert_eq!(
            five.action,
            Some(LocalActionButton {
                action: LocalAction::CancelShutdown,
                title: "Cancel",
            })
        );
    }
}
