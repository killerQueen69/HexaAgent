use super::mic_icon;
use crate::{
    agent::{Command, MqttStatus, Status},
    home_assistant::HaStatus,
    plugins::{PluginSnapshot, protocol::PluginId},
    privacy::MicState,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs,
    path::Path,
};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuId, MenuItem, PredefinedMenuItem},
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

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Visibility {
    mic_use: bool,
    mic_privacy: bool,
    mqtt: bool,
    home_assistant: bool,
    camera_use: bool,
    mic_toggle: bool,
    #[serde(default)]
    plugins: BTreeMap<String, bool>,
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
            plugins: BTreeMap::new(),
        }
    }
}

impl Visibility {
    pub(super) fn get(&self, item: TrayItem) -> bool {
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

    pub(super) fn plugin_shown(&self, id: &PluginId) -> bool {
        self.plugins.get(id.as_str()).copied().unwrap_or(true)
    }

    pub(super) fn set_plugin_shown(&mut self, id: &PluginId, shown: bool) {
        self.plugins.insert(id.as_str().to_owned(), shown);
    }

    pub(super) fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path.with_file_name("tray.toml")) {
            Ok(raw) => Ok(toml::from_str(&raw)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn save(&self, path: &Path) -> Result<()> {
        crate::atomic_file::replace(
            &path.with_file_name("tray.toml"),
            toml::to_string(self)?.as_bytes(),
        )?;
        Ok(())
    }
}

struct PluginTrayRow {
    plugin_id: PluginId,
    item: MenuItem,
    action_id: Option<String>,
    #[cfg(target_os = "macos")]
    label: String,
    #[cfg(target_os = "macos")]
    right_label: Option<String>,
    #[cfg(target_os = "macos")]
    menu_index: Option<usize>,
}

fn format_plugin_tray_text(label: &str, right_label: Option<&str>) -> String {
    let Some(right) = right_label.map(str::trim).filter(|s| !s.is_empty()) else {
        return label.to_owned();
    };
    #[cfg(windows)]
    {
        format!("{label}\t{right}")
    }
    #[cfg(not(windows))]
    {
        format!("{label}  {right}")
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
    visibility: RefCell<Visibility>,
    error_rows: Cell<(bool, bool, bool)>,
    plugin_rows: RefCell<Vec<PluginTrayRow>>,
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
        {
            detach_macos_tray_target(&icon);
            wake_macos();
        }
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
            visibility: RefCell::new(visibility.clone()),
            error_rows: Cell::new((false, false, false)),
            plugin_rows: RefCell::new(Vec::new()),
        };
        tray.rebuild_menu(&visibility, (false, false, false))?;
        Ok(tray)
    }

    pub(super) fn set_visibility(&self, visibility: &Visibility) -> Result<()> {
        *self.visibility.borrow_mut() = visibility.clone();
        self.rebuild_menu(visibility, self.error_rows.get())
    }

    pub(super) fn sync_plugin_tray(
        &self,
        snapshots: &[PluginSnapshot],
        visibility: &Visibility,
    ) -> Result<()> {
        *self.visibility.borrow_mut() = visibility.clone();
        let desired: Vec<(&PluginId, &crate::plugins::protocol::PluginTrayItem)> = snapshots
            .iter()
            .filter_map(|s| {
                (s.has_capability("tray") && visibility.plugin_shown(&s.id))
                    .then(|| s.tray_item.as_ref().map(|item| (&s.id, item)))
                    .flatten()
            })
            .collect();

        let same_ids = {
            let rows = self.plugin_rows.borrow();
            rows.len() == desired.len()
                && rows
                    .iter()
                    .zip(desired.iter())
                    .all(|(r, (pid, _))| &r.plugin_id == *pid)
        };

        if same_ids {
            {
                let mut rows = self.plugin_rows.borrow_mut();
                for (row, (_, spec)) in rows.iter_mut().zip(desired) {
                    let text = format_plugin_tray_text(&spec.label, spec.right_label.as_deref());
                    row.item.set_text(&text);
                    row.item
                        .set_enabled(spec.enabled && spec.action_id.is_some());
                    row.action_id = spec.action_id.clone();
                    #[cfg(target_os = "macos")]
                    {
                        row.label = spec.label.clone();
                        row.right_label = spec.right_label.clone();
                    }
                }
            }
            #[cfg(target_os = "macos")]
            self.align_macos_plugin_rows();
            return Ok(());
        }

        {
            let mut rows = self.plugin_rows.borrow_mut();
            rows.clear();
            for (pid, spec) in desired {
                let text = format_plugin_tray_text(&spec.label, spec.right_label.as_deref());
                let item = MenuItem::new(&text, spec.enabled && spec.action_id.is_some(), None);
                rows.push(PluginTrayRow {
                    plugin_id: pid.clone(),
                    item,
                    action_id: spec.action_id.clone(),
                    #[cfg(target_os = "macos")]
                    label: spec.label.clone(),
                    #[cfg(target_os = "macos")]
                    right_label: spec.right_label.clone(),
                    #[cfg(target_os = "macos")]
                    menu_index: None,
                });
            }
        }
        self.rebuild_menu(visibility, self.error_rows.get())
    }

    pub(super) fn plugin_action_for_menu_id(&self, id: &MenuId) -> Option<(PluginId, String)> {
        self.plugin_rows.borrow().iter().find_map(|row| {
            (row.item.id() == id)
                .then(|| {
                    row.action_id
                        .as_ref()
                        .map(|a| (row.plugin_id.clone(), a.clone()))
                })
                .flatten()
        })
    }

    fn rebuild_menu(
        &self,
        visibility: &Visibility,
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
        {
            let mut rows = self.plugin_rows.borrow_mut();
            if !rows.is_empty() {
                for row in rows.iter_mut() {
                    let idx = self.menu.items().len();
                    self.menu.append(&row.item)?;
                    #[cfg(target_os = "macos")]
                    {
                        row.menu_index = Some(idx);
                    }
                    #[cfg(not(target_os = "macos"))]
                    let _ = idx;
                }
                self.menu.append(&PredefinedMenuItem::separator())?;
            }
        }
        if show_log {
            self.menu.append(&self.open_log)?;
        }
        self.menu.append_items(&[&self.settings, &self.quit])?;
        #[cfg(target_os = "macos")]
        self.align_macos_plugin_rows();
        Ok(())
    }
    pub(super) fn update(
        &self,
        s: &Status,
        old: Option<&Status>,
        visibility: &Visibility,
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
        #[cfg(target_os = "macos")]
        self.align_macos_plugin_rows();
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
        let vis = self.visibility.borrow().clone();
        let _ = self.rebuild_menu(&vis, (false, false, true));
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
        let vis = self.visibility.borrow().clone();
        let _ = self.rebuild_menu(&vis, (true, true, true));
    }
    #[cfg(target_os = "macos")]
    fn align_macos_plugin_rows(&self) {
        let rows = self.plugin_rows.borrow();
        if rows.is_empty() {
            return;
        }
        align_macos_menu_right_labels(&self.menu, &rows);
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
fn align_macos_menu_right_labels(menu: &Menu, rows: &[PluginTrayRow]) {
    use objc2::{
        class, msg_send,
        rc::{Allocated, Retained},
        runtime::AnyObject,
    };
    use objc2_core_foundation::CGSize;
    use objc2_foundation::{NSArray, NSDictionary, NSString};
    use tray_icon::menu::ContextMenu;

    const NS_TEXT_ALIGNMENT_RIGHT: isize = 2;
    const MENU_CONTENT_INSET: f64 = 34.0;

    let ns_menu = menu.ns_menu() as *mut AnyObject;
    if ns_menu.is_null() {
        return;
    }
    let font_key = NSString::from_str("NSFont");
    let ps_key = NSString::from_str("NSParagraphStyle");
    let empty_dict = NSDictionary::<NSString, AnyObject>::new();

    // SAFETY: Called on main thread; `ns_menu` is a live `NSMenu` owned by `menu`. Bounds are
    // checked via `numberOfItems` before `itemAtIndex:`. Clearing `attributedTitle` before calling
    // `[ns_menu size]` measures the natural menu width so the right tab aligns with the divider.
    unsafe {
        let count: isize = msg_send![ns_menu, numberOfItems];
        let nil: *const AnyObject = std::ptr::null();
        let mut any_right = false;
        for row in rows {
            if let Some(idx) = row.menu_index
                && (idx as isize) < count
            {
                let item: *mut AnyObject = msg_send![ns_menu, itemAtIndex: idx as isize];
                if !item.is_null() {
                    let _: () = msg_send![item, setAttributedTitle: nil];
                }
                if row
                    .right_label
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
                {
                    any_right = true;
                }
            }
        }
        if !any_right {
            return;
        }
        let Some(font): Option<Retained<AnyObject>> =
            msg_send![class!(NSFont), menuFontOfSize: 0.0f64]
        else {
            return;
        };
        let _: () = msg_send![ns_menu, update];
        let menu_size: CGSize = msg_send![ns_menu, size];
        let font_attrs = NSDictionary::<NSString, AnyObject>::from_slices(&[&*font_key], &[&*font]);

        for row in rows {
            let Some(idx) = row.menu_index else {
                continue;
            };
            if (idx as isize) >= count {
                continue;
            }
            let Some(right) = row
                .right_label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let item: *mut AnyObject = msg_send![ns_menu, itemAtIndex: idx as isize];
            if item.is_null() {
                continue;
            }
            let min_text = NSString::from_str(&format!("{}  {right}", row.label));
            let min_size: CGSize = msg_send![&*min_text, sizeWithAttributes: &*font_attrs];
            let tab_loc = (menu_size.width - MENU_CONTENT_INSET).max(min_size.width);

            let tab_alloc: Allocated<AnyObject> = msg_send![class!(NSTextTab), alloc];
            let tab: Retained<AnyObject> = msg_send![
                tab_alloc,
                initWithTextAlignment: NS_TEXT_ALIGNMENT_RIGHT,
                location: tab_loc,
                options: &*empty_dict
            ];
            let tabs = NSArray::from_retained_slice(&[tab]);
            let ps: Retained<AnyObject> = msg_send![class!(NSMutableParagraphStyle), new];
            let _: () = msg_send![&*ps, setTabStops: &*tabs];
            let _: () = msg_send![&*ps, setDefaultTabInterval: tab_loc];

            let attrs = NSDictionary::<NSString, AnyObject>::from_slices(
                &[&*font_key, &*ps_key],
                &[&*font, &*ps],
            );
            let title = NSString::from_str(&format!("{}\t{right}", row.label));
            let attr_alloc: Allocated<AnyObject> = msg_send![class!(NSAttributedString), alloc];
            let attr_title: Retained<AnyObject> =
                msg_send![attr_alloc, initWithString: &*title, attributes: &*attrs];
            let _: () = msg_send![item, setAttributedTitle: &*attr_title];
        }
    }
}
#[cfg(target_os = "macos")]
fn detach_macos_tray_target(icon: &TrayIcon) {
    use objc2::{msg_send, rc::Retained, runtime::AnyObject};
    use objc2_foundation::NSArray;

    let Some(status_item) = icon.ns_status_item() else {
        return;
    };
    // SAFETY: Called on the main thread right after `TrayIconBuilder::build`. `status_item` is a
    // live `NSStatusItem`, and `button` / `subviews` are standard AppKit accessors. Removing
    // `tray-icon`'s `TaoTrayTarget` overlay view lets `NSStatusBarButton` handle clicks natively
    // instead of forwarding via `performClick:nil`, so the menu opens on non-main displays too.
    unsafe {
        let button: *mut AnyObject = msg_send![&*status_item, button];
        if button.is_null() {
            return;
        }
        let subviews: Retained<NSArray<AnyObject>> = msg_send![button, subviews];
        let targets: Vec<Retained<AnyObject>> = subviews
            .iter()
            .filter(|view| view.class().name() == c"TaoTrayTarget")
            .collect();
        for view in targets {
            let _: () = msg_send![&*view, removeFromSuperview];
        }
    }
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
        let pid = PluginId::parse("hexaflow").unwrap();
        assert!(visibility.plugin_shown(&pid));
        visibility.set_plugin_shown(&pid, false);
        visibility.save(&path)?;
        let restored = Visibility::load(&path)?;
        assert!(!restored.get(TrayItem::HomeAssistant));
        assert!(!restored.get(TrayItem::MicToggle));
        assert!(!restored.get(TrayItem::CameraUse));
        assert!(restored.get(TrayItem::Mqtt));
        assert!(restored.get(TrayItem::MicUse));
        assert!(!restored.plugin_shown(&pid));
        assert!(!path.exists());
        Ok(())
    }
}
