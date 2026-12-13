use super::mic_icon;
use crate::{
    agent::{Command, MqttStatus, Status},
    home_assistant::HaStatus,
    privacy::MicState,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{cell::Cell, fs, path::Path};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuItem, PredefinedMenuItem},
};

pub(super) fn mic_label(mic: MicState) -> &'static str {
    match mic {
        MicState::Enabled => "Microphone on",
        MicState::Muted => "Microphones muted",
        MicState::Mixed => "Some inputs muted",
        MicState::Error => "Microphone control error",
        MicState::Unknown => "Microphone state unknown",
    }
}
pub(super) fn capture_names(capture: &crate::audio::Capture) -> String {
    capture
        .clients
        .iter()
        .map(|client| client.as_deref().unwrap_or("Unknown app"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn usage_label(device: &str, capture: &crate::audio::Capture) -> String {
    match capture.in_use() {
        Some(true) => format!("{device} in use by {}", capture_names(capture)),
        Some(false) => format!("{device} use: idle"),
        None => format!("{device} use: unknown"),
    }
}
fn privacy_label(s: &Status) -> &'static str {
    if s.locked {
        "Door privacy: mic locked"
    } else if s.ha_offline {
        "Door privacy: paused (HA offline)"
    } else if !s.door_protection {
        "Door privacy: off"
    } else if !s.fresh {
        "Door privacy: syncing..."
    } else {
        "Door privacy: ready"
    }
}

fn mqtt_has_error(status: MqttStatus) -> bool {
    matches!(
        status,
        MqttStatus::Unreachable | MqttStatus::ConnectionFailed | MqttStatus::SubscriptionFailed
    )
}

fn ha_has_error(status: HaStatus) -> bool {
    matches!(status, HaStatus::Offline | HaStatus::AuthenticationFailed)
}

fn mqtt_label(status: MqttStatus) -> &'static str {
    match status {
        MqttStatus::NotConfigured => "MQTT: not configured",
        MqttStatus::Connecting => "MQTT: connecting",
        MqttStatus::Unreachable => "MQTT: broker unreachable",
        MqttStatus::ConnectionFailed => "MQTT: connection failed",
        MqttStatus::SubscriptionFailed => "MQTT: topic access failed",
        MqttStatus::Connected => "MQTT: connected",
    }
}

pub(super) fn ha_label(status: HaStatus) -> &'static str {
    match status {
        HaStatus::NotConfigured => "HA: not configured",
        HaStatus::Connecting => "HA: connecting",
        HaStatus::Connected => "HA: connected",
        HaStatus::Offline => "HA: offline",
        HaStatus::AuthenticationFailed => "HA: authentication failed",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TrayItem {
    MicUse,
    MicPrivacy,
    Mqtt,
    HomeAssistant,
    CameraUse,
    MicToggle,
}

impl TrayItem {
    pub(super) const ALL: [Self; 6] = [
        Self::MicToggle,
        Self::MicUse,
        Self::CameraUse,
        Self::MicPrivacy,
        Self::Mqtt,
        Self::HomeAssistant,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::MicUse => "Mic use",
            Self::MicPrivacy => "Door privacy",
            Self::Mqtt => "MQTT status",
            Self::HomeAssistant => "Home Assistant status",
            Self::CameraUse => "Camera use",
            Self::MicToggle => "Microphone mute toggle",
        }
    }

    pub(super) const fn shows_on_error(self) -> bool {
        matches!(self, Self::Mqtt | Self::HomeAssistant)
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Visibility {
    mic_use: bool,
    mic_privacy: bool,
    mqtt: bool,
    home_assistant: bool,
    camera_use: bool,
    mic_toggle: bool,
}

impl Default for Visibility {
    fn default() -> Self {
        Self {
            mic_use: true,
            mic_privacy: true,
            mqtt: false,
            home_assistant: false,
            camera_use: cfg!(any(target_os = "macos", windows, target_os = "linux")),
            mic_toggle: true,
        }
    }
}

impl Visibility {
    pub(super) fn get(self, item: TrayItem) -> bool {
        match item {
            TrayItem::MicUse => self.mic_use,
            TrayItem::MicPrivacy => self.mic_privacy,
            TrayItem::Mqtt => self.mqtt,
            TrayItem::HomeAssistant => self.home_assistant,
            TrayItem::CameraUse => self.camera_use,
            TrayItem::MicToggle => self.mic_toggle,
        }
    }

    pub(super) fn set(&mut self, item: TrayItem, shown: bool) {
        match item {
            TrayItem::MicUse => self.mic_use = shown,
            TrayItem::MicPrivacy => self.mic_privacy = shown,
            TrayItem::Mqtt => self.mqtt = shown,
            TrayItem::HomeAssistant => self.home_assistant = shown,
            TrayItem::CameraUse => self.camera_use = shown,
            TrayItem::MicToggle => self.mic_toggle = shown,
        }
    }

    pub(super) fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path.with_file_name("tray.toml")) {
            Ok(raw) => Ok(toml::from_str(&raw)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn save(self, path: &Path) -> Result<()> {
        crate::atomic_file::replace(
            &path.with_file_name("tray.toml"),
            toml::to_string(&self)?.as_bytes(),
        )?;
        Ok(())
    }
}

pub(super) struct Indicator {
    icon: TrayIcon,
    menu: Menu,
    capture: MenuItem,
    privacy: MenuItem,
    mqtt: MenuItem,
    ha: MenuItem,
    camera_use: MenuItem,
    pub(super) open_log: MenuItem,
    pub(super) settings: MenuItem,
    pub(super) mute_toggle: MenuItem,
    pub(super) quit: MenuItem,
    visibility: Cell<Visibility>,
    error_rows: Cell<(bool, bool, bool)>,
}
pub(super) fn can_mute(s: &Status) -> bool {
    !s.locked && matches!(s.mic, MicState::Enabled | MicState::Mixed | MicState::Error)
}

pub(super) fn mute_toggle(s: &Status) -> (&'static str, Option<Command>) {
    if s.mic == MicState::Muted {
        (
            "Unmute microphones",
            s.can_unmute().then_some(Command::Unmute),
        )
    } else {
        ("Mute microphones", can_mute(s).then_some(Command::Mute))
    }
}

impl Indicator {
    pub(super) fn new(visibility: Visibility) -> Result<Self> {
        let menu = Menu::new();
        let capture = MenuItem::new("Mic use: unknown", false, None);
        let privacy = MenuItem::new("Door privacy: syncing...", false, None);
        let mqtt = MenuItem::new("MQTT: checking status", false, None);
        let ha = MenuItem::new("HA: checking status", false, None);
        let camera_use = MenuItem::new("Camera use: unknown", false, None);
        let open_log = MenuItem::new("Open log", true, None);
        let settings = MenuItem::new("Settings", true, None);
        let mute_toggle = MenuItem::new("Mute microphones", false, None);
        let quit = MenuItem::new("Quit", false, None);
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            .with_tooltip("HexaAgent - checking microphone")
            .with_icon(tray_icon(MicState::Unknown, false, false)?)
            .build()?;
        #[cfg(target_os = "macos")]
        wake_macos();
        let tray = Self {
            icon,
            menu,
            open_log,
            settings,
            capture,
            privacy,
            mqtt,
            ha,
            camera_use,
            mute_toggle,
            quit,
            visibility: Cell::new(visibility),
            error_rows: Cell::new((false, false, false)),
        };
        tray.rebuild_menu(visibility, (false, false, false))?;
        Ok(tray)
    }

    pub(super) fn set_visibility(&self, visibility: Visibility) -> Result<()> {
        self.visibility.set(visibility);
        self.rebuild_menu(visibility, self.error_rows.get())
    }

    fn rebuild_menu(
        &self,
        visibility: Visibility,
        (mqtt_err, ha_err, show_log): (bool, bool, bool),
    ) -> Result<()> {
        self.error_rows.set((mqtt_err, ha_err, show_log));
        for position in (0..self.menu.items().len()).rev() {
            self.menu.remove_at(position);
        }
        if visibility.get(TrayItem::MicToggle) {
            self.menu.append(&self.mute_toggle)?;
            self.menu.append(&PredefinedMenuItem::separator())?;
        }
        let mut has_status = false;
        for (shown, row) in [
            (visibility.get(TrayItem::MicUse), &self.capture),
            (visibility.get(TrayItem::CameraUse), &self.camera_use),
            (visibility.get(TrayItem::MicPrivacy), &self.privacy),
            (visibility.get(TrayItem::Mqtt) || mqtt_err, &self.mqtt),
            (visibility.get(TrayItem::HomeAssistant) || ha_err, &self.ha),
        ] {
            if shown {
                self.menu.append(row)?;
                has_status = true;
            }
        }
        if has_status {
            self.menu.append(&PredefinedMenuItem::separator())?;
        }
        if show_log {
            self.menu.append(&self.open_log)?;
        }
        self.menu.append_items(&[&self.settings, &self.quit])?;
        Ok(())
    }
    pub(super) fn update(
        &self,
        s: &Status,
        old: Option<&Status>,
        visibility: Visibility,
    ) -> Result<()> {
        let camera_active = s.camera.in_use() == Some(true);
        if old.is_none_or(|old| {
            s.mic != old.mic
                || s.capture_active != old.capture_active
                || camera_active != (old.camera.in_use() == Some(true))
        }) {
            self.set_icon(s.mic, s.capture_active, camera_active)?;
        }
        let mic = mic_label(s.mic);
        let capture = usage_label("Mic", &s.capture);
        self.capture.set_text(&capture);
        self.privacy.set_text(privacy_label(s));
        self.mqtt.set_text(mqtt_label(s.mqtt));
        self.ha.set_text(ha_label(s.ha));
        self.camera_use.set_text(usage_label("Camera", &s.camera));
        let errors = (
            mqtt_has_error(s.mqtt),
            ha_has_error(s.ha) || s.ha_offline,
            mqtt_has_error(s.mqtt)
                || ha_has_error(s.ha)
                || s.ha_offline
                || s.mic == MicState::Error,
        );
        if errors != self.error_rows.get() {
            self.rebuild_menu(visibility, errors)?;
        }
        let (label, command) = mute_toggle(s);
        self.mute_toggle.set_text(label);
        self.mute_toggle.set_enabled(command.is_some());
        self.quit.set_enabled(s.can_quit());
        if visibility.get(TrayItem::MicUse) && s.mic == MicState::Enabled {
            self.set_status(&capture, "")?;
        } else {
            self.set_status(
                mic,
                if visibility.get(TrayItem::MicUse) {
                    &capture
                } else {
                    ""
                },
            )?;
        }
        Ok(())
    }
    fn set_icon(&self, state: MicState, capture_active: bool, camera_active: bool) -> Result<()> {
        self.icon
            .set_icon(Some(tray_icon(state, capture_active, camera_active)?))?;
        Ok(())
    }
    fn set_status(&self, mic: &str, detail: &str) -> Result<()> {
        self.icon.set_tooltip(Some(if detail.is_empty() {
            format!("HexaAgent | {mic}")
        } else {
            format!("HexaAgent | {mic} | {detail}")
        }))?;
        Ok(())
    }
    pub(super) fn indicator_failed(&self) {
        let _ = self.set_icon(MicState::Error, false, false);
        let _ = self.set_status("Indicator error", "Open log for details");
        self.privacy
            .set_text("Indicator error — open log for details");
        self.mute_toggle.set_enabled(false);
        self.quit.set_enabled(false);
        let _ = self.rebuild_menu(self.visibility.get(), (false, false, true));
    }
    pub(super) fn failed(&self) {
        let _ = self.set_icon(MicState::Error, false, false);
        self.privacy
            .set_text("Door privacy stopped — open log for details");
        self.capture.set_text("Mic use: unknown");
        self.mqtt.set_text("MQTT: stopped");
        self.ha.set_text("HA: stopped");
        self.camera_use.set_text("Camera use: unknown");
        self.mute_toggle.set_enabled(false);
        self.quit.set_enabled(true);
        let _ = self.set_status("HexaAgent stopped", "Open log for details");
        let _ = self.rebuild_menu(self.visibility.get(), (true, true, true));
    }
}
fn tray_icon(state: MicState, capture_active: bool, camera_active: bool) -> Result<Icon> {
    Ok(Icon::from_rgba(
        mic_icon::tray_rgba(state, capture_active, camera_active),
        mic_icon::SIZE,
        mic_icon::SIZE,
    )?)
}
#[cfg(target_os = "macos")]
fn wake_macos() {
    use std::ffi::c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRunLoopGetMain() -> *mut c_void;
        fn CFRunLoopWakeUp(run_loop: *mut c_void);
    }
    // SAFETY: CFRunLoopGetMain returns the main run loop (or null) and CFRunLoopWakeUp is thread-safe.
    unsafe {
        let r = CFRunLoopGetMain();
        if !r.is_null() {
            CFRunLoopWakeUp(r);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn usage_labels_format_active_clients() {
        let capture = Status {
            mic: MicState::Enabled,
            capture_active: true,
            capture: crate::audio::Capture {
                clients: [Some("Discord".into())].into(),
                complete: true,
            },
            ..Status::default()
        };
        let muted = Status {
            mic: MicState::Muted,
            capture_active: false,
            ..capture.clone()
        };
        assert_eq!(usage_label("Mic", &muted.capture), "Mic in use by Discord");
        assert_eq!(
            usage_label("Camera", &capture.capture),
            "Camera in use by Discord"
        );
    }

    #[test]
    fn idle_usage_label_reports_idle() {
        let idle = Status {
            mic: MicState::Enabled,
            capture: crate::audio::Capture {
                complete: true,
                ..Default::default()
            },
            ..Status::default()
        };
        assert_eq!(usage_label("Mic", &idle.capture), "Mic use: idle");
    }

    #[test]
    fn mute_toggle_offers_one_action_and_respects_privacy() {
        let mut s = Status {
            mic: MicState::Enabled,
            mqtt: MqttStatus::Connected,
            fresh: true,
            ..Status::default()
        };
        assert!(matches!(
            mute_toggle(&s),
            ("Mute microphones", Some(Command::Mute))
        ));
        s.mic = MicState::Muted;
        assert!(matches!(
            mute_toggle(&s),
            ("Unmute microphones", Some(Command::Unmute))
        ));
        // Unconfirmed door state (fresh == false, unlocked) still allows manual unmute/quit.
        s.fresh = false;
        assert!(matches!(
            mute_toggle(&s),
            ("Unmute microphones", Some(Command::Unmute))
        ));
        assert!(s.can_quit());
        s.fresh = true;
        s.locked = true;
        assert!(matches!(mute_toggle(&s), ("Unmute microphones", None)));
        assert!(!s.can_quit());
        s.locked = false;
        s.mic = MicState::Mixed;
        assert!(matches!(
            mute_toggle(&s),
            ("Mute microphones", Some(Command::Mute))
        ));
        s.mic = MicState::Unknown;
        assert!(matches!(mute_toggle(&s), ("Mute microphones", None)));

        s.mic = MicState::Muted;
        s.mqtt = MqttStatus::Unreachable;
        s.fresh = false;
        s.door_protection = false;
        assert!(matches!(
            mute_toggle(&s),
            ("Unmute microphones", Some(Command::Unmute))
        ));
        assert!(s.can_quit());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn tray_preferences_roundtrip_with_independent_defaults() -> Result<()> {
        let dirs = tempfile::tempdir()?;
        let path = dirs.path().join("config.toml");
        let mut visibility = Visibility::load(&path)?;
        assert!(visibility.get(TrayItem::MicUse));
        assert!(!visibility.get(TrayItem::Mqtt));
        assert!(!visibility.get(TrayItem::HomeAssistant));
        visibility.set(TrayItem::Mqtt, true);
        visibility.set(TrayItem::MicToggle, false);
        visibility.set(TrayItem::CameraUse, false);
        visibility.save(&path)?;
        let restored = Visibility::load(&path)?;
        assert!(!restored.get(TrayItem::HomeAssistant));
        assert!(!restored.get(TrayItem::MicToggle));
        assert!(!restored.get(TrayItem::CameraUse));
        assert!(restored.get(TrayItem::Mqtt));
        assert!(restored.get(TrayItem::MicUse));
        assert!(!path.exists());
        Ok(())
    }
}
