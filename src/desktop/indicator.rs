use super::app_icon;
use crate::{
    agent::{MqttStatus, Status},
    home_assistant::HaStatus,
    plugins::{
        PluginSnapshot,
        protocol::{PluginId, TrayIconState},
    },
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    fs,
    path::Path,
};
use tray_icon::menu::{Menu, MenuId, MenuItem, PredefinedMenuItem};
#[cfg(not(target_os = "macos"))]
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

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
    Mqtt,
    HomeAssistant,
    CameraUse,
}

impl TrayItem {
    pub(super) const ALL: [Self; 4] = [
        Self::MicUse,
        Self::CameraUse,
        Self::Mqtt,
        Self::HomeAssistant,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::MicUse => "Mic use",
            Self::Mqtt => "MQTT status",
            Self::HomeAssistant => "Home Assistant status",
            Self::CameraUse => "Camera use",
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
    mqtt: bool,
    home_assistant: bool,
    camera_use: bool,
}

impl Default for Visibility {
    fn default() -> Self {
        Self {
            mic_use: true,
            mqtt: false,
            home_assistant: false,
            camera_use: cfg!(any(target_os = "macos", windows, target_os = "linux")),
        }
    }
}

impl Visibility {
    pub(super) fn get(&self, item: TrayItem) -> bool {
        match item {
            TrayItem::MicUse => self.mic_use,
            TrayItem::Mqtt => self.mqtt,
            TrayItem::HomeAssistant => self.home_assistant,
            TrayItem::CameraUse => self.camera_use,
        }
    }

    pub(super) fn set(&mut self, item: TrayItem, shown: bool) {
        match item {
            TrayItem::MicUse => self.mic_use = shown,
            TrayItem::Mqtt => self.mqtt = shown,
            TrayItem::HomeAssistant => self.home_assistant = shown,
            TrayItem::CameraUse => self.camera_use = shown,
        }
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
    #[cfg(target_os = "macos")]
    icon: MacStatusItem,
    #[cfg(not(target_os = "macos"))]
    icon: TrayIcon,
    menu: Menu,
    capture: MenuItem,
    mqtt: MenuItem,
    ha: MenuItem,
    camera_use: MenuItem,
    pub(super) open_log: MenuItem,
    pub(super) settings: MenuItem,
    pub(super) quit: MenuItem,
    visibility: RefCell<Visibility>,
    error_rows: Cell<(bool, bool, bool)>,
    icon_state: Cell<(TrayIconState, bool, bool)>,
    plugin_rows: RefCell<Vec<PluginTrayRow>>,
}

impl Indicator {
    pub(super) fn new(visibility: Visibility) -> Result<Self> {
        let menu = Menu::new();
        let capture = MenuItem::new("Mic use: unknown", false, None);
        let mqtt = MenuItem::new("MQTT: checking status", false, None);
        let ha = MenuItem::new("HA: checking status", false, None);
        let camera_use = MenuItem::new("Camera use: unknown", false, None);
        let open_log = MenuItem::new("Open log", true, None);
        let settings = MenuItem::new("Settings", true, None);
        let quit = MenuItem::new("Quit", true, None);
        #[cfg(target_os = "macos")]
        let icon = {
            let item = MacStatusItem::new(&menu, "HexaAgent", TrayIconState::Normal, false, false)?;
            wake_macos();
            item
        };
        #[cfg(not(target_os = "macos"))]
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            .with_tooltip("HexaAgent")
            .with_icon(tray_icon(TrayIconState::Normal, false, false)?)
            .build()?;
        let tray = Self {
            icon,
            menu,
            open_log,
            settings,
            capture,
            mqtt,
            ha,
            camera_use,
            quit,
            visibility: RefCell::new(visibility.clone()),
            error_rows: Cell::new((false, false, false)),
            icon_state: Cell::new((TrayIconState::Normal, false, false)),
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
        let plugin_icon = snapshots
            .iter()
            .filter(|s| s.has_capability("tray"))
            .find_map(|s| s.tray_icon_state)
            .unwrap_or(TrayIconState::Normal);
        let (_, mic_active, camera_active) = self.icon_state.get();
        self.refresh_icon(plugin_icon, mic_active, camera_active)?;
        let desired: Vec<(&PluginId, &crate::plugins::protocol::PluginTrayItem)> = snapshots
            .iter()
            .filter_map(|s| {
                s.has_capability("tray")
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
        let mut has_status = false;
        for (shown, row) in [
            (visibility.get(TrayItem::MicUse), &self.capture),
            (visibility.get(TrayItem::CameraUse), &self.camera_use),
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
        _old: Option<&Status>,
        visibility: &Visibility,
    ) -> Result<()> {
        let mic_active = s.capture.in_use() == Some(true);
        let camera_active = s.camera.in_use() == Some(true);
        let (plugin_icon, _, _) = self.icon_state.get();
        self.refresh_icon(plugin_icon, mic_active, camera_active)?;
        let capture = usage_label("Mic", &s.capture);
        self.capture.set_text(&capture);
        self.mqtt.set_text(mqtt_label(s.mqtt));
        self.ha.set_text(ha_label(s.ha));
        self.camera_use.set_text(usage_label("Camera", &s.camera));
        let errors = (
            mqtt_has_error(s.mqtt),
            ha_has_error(s.ha),
            mqtt_has_error(s.mqtt) || ha_has_error(s.ha),
        );
        if errors != self.error_rows.get() {
            self.rebuild_menu(visibility, errors)?;
        }
        self.quit.set_enabled(true);
        #[cfg(target_os = "macos")]
        self.align_macos_plugin_rows();
        if visibility.get(TrayItem::MicUse) {
            self.set_status(&capture, "")?;
        } else {
            self.set_status("Ready", "")?;
        }
        Ok(())
    }
    fn refresh_icon(
        &self,
        state: TrayIconState,
        mic_active: bool,
        camera_active: bool,
    ) -> Result<()> {
        let next = (state, mic_active, camera_active);
        if next != self.icon_state.get() {
            #[cfg(target_os = "macos")]
            self.icon.set_icon(state, mic_active, camera_active)?;
            #[cfg(not(target_os = "macos"))]
            self.icon
                .set_icon(Some(tray_icon(state, mic_active, camera_active)?))?;
            self.icon_state.set(next);
        }
        Ok(())
    }
    fn set_status(&self, title: &str, detail: &str) -> Result<()> {
        let tooltip = if detail.is_empty() {
            format!("HexaAgent | {title}")
        } else {
            format!("HexaAgent | {title} | {detail}")
        };
        #[cfg(target_os = "macos")]
        self.icon.set_tooltip(&tooltip);
        #[cfg(not(target_os = "macos"))]
        self.icon.set_tooltip(Some(tooltip))?;
        Ok(())
    }
    pub(super) fn indicator_failed(&self) {
        let _ = self.refresh_icon(TrayIconState::Error, false, false);
        let _ = self.set_status("Indicator error", "Open log for details");
        self.quit.set_enabled(true);
        let vis = self.visibility.borrow().clone();
        let _ = self.rebuild_menu(&vis, (false, false, true));
    }
    pub(super) fn failed(&self) {
        let _ = self.refresh_icon(TrayIconState::Error, false, false);
        self.capture.set_text("Mic use: unknown");
        self.mqtt.set_text("MQTT: stopped");
        self.ha.set_text("HA: stopped");
        self.camera_use.set_text("Camera use: unknown");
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
#[cfg(not(target_os = "macos"))]
fn tray_icon(state: TrayIconState, mic_active: bool, camera_active: bool) -> Result<Icon> {
    let (rgba, width, height) = app_icon::tray_rgba(state, mic_active, camera_active)?;
    Ok(Icon::from_rgba(rgba, width, height)?)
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
    const ATTRIBUTED_TITLE_SLACK: f64 = 2.0;

    let ns_menu = menu.ns_menu() as *mut AnyObject;
    if ns_menu.is_null() {
        return;
    }
    let font_key = NSString::from_str("NSFont");
    let ps_key = NSString::from_str("NSParagraphStyle");
    let empty_dict = NSDictionary::<NSString, AnyObject>::new();

    // SAFETY: Called on main thread; `ns_menu` is a live `NSMenu` owned by `menu`. Bounds are
    // checked via `numberOfItems` before `itemAtIndex:`. Width is measured directly from item
    // titles instead of calling `[ns_menu size]`/`[ns_menu update]`, which forces off-screen menu
    // realization on macOS and breaks opening `NSStatusItem.menu` on secondary displays.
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
        let font_attrs = NSDictionary::<NSString, AnyObject>::from_slices(&[&*font_key], &[&*font]);
        let mut max_text_width: f64 = 0.0;
        for i in 0..count {
            let item: *mut AnyObject = msg_send![ns_menu, itemAtIndex: i];
            if item.is_null() {
                continue;
            }
            let is_sep: bool = msg_send![item, isSeparatorItem];
            if is_sep {
                continue;
            }
            let title: Option<Retained<NSString>> = msg_send![item, title];
            if let Some(title) = title {
                let sz: CGSize = msg_send![&*title, sizeWithAttributes: &*font_attrs];
                if sz.width > max_text_width {
                    max_text_width = sz.width;
                }
            }
        }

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
            let tab_loc = (max_text_width - ATTRIBUTED_TITLE_SLACK).max(min_size.width);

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
struct MacStatusItem {
    status_item: objc2::rc::Retained<objc2::runtime::AnyObject>,
}

#[cfg(target_os = "macos")]
impl MacStatusItem {
    fn new(
        menu: &Menu,
        tooltip: &str,
        state: TrayIconState,
        mic_active: bool,
        camera_active: bool,
    ) -> Result<Self> {
        use anyhow::Context;
        use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};
        use tray_icon::menu::ContextMenu;

        const NS_VARIABLE_STATUS_ITEM_LENGTH: f64 = -1.0;

        // SAFETY: Called on the main thread; creates a standard AppKit `NSStatusItem` with no
        // custom subviews so `NSStatusBarButton` handles clicks natively across all displays/Spaces.
        let status_item: Retained<AnyObject> = unsafe {
            let bar: *mut AnyObject = msg_send![class!(NSStatusBar), systemStatusBar];
            let item: Option<Retained<AnyObject>> =
                msg_send![bar, statusItemWithLength: NS_VARIABLE_STATUS_ITEM_LENGTH];
            item.context("NSStatusBar.systemStatusBar returned nil status item")?
        };
        let this = Self { status_item };
        this.set_icon(state, mic_active, camera_active)?;
        this.set_tooltip(tooltip);
        let ns_menu = menu.ns_menu() as *mut AnyObject;
        if !ns_menu.is_null() {
            // SAFETY: `status_item` and `ns_menu` are live AppKit objects on the main thread.
            unsafe {
                let _: () = msg_send![&*this.status_item, setMenu: ns_menu];
            }
        }
        Ok(this)
    }

    fn set_icon(&self, state: TrayIconState, mic_active: bool, camera_active: bool) -> Result<()> {
        use anyhow::Context;
        use objc2::{AnyThread, msg_send, runtime::AnyObject};
        use objc2_app_kit::NSImage;
        use objc2_foundation::{NSData, NSSize};

        let (rgba, width, height) = app_icon::tray_rgba(state, mic_active, camera_active)?;
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&rgba)?;
        }
        let icon_height: f64 = 18.0;
        let icon_width: f64 = (width as f64) / (height as f64 / icon_height);
        let data = NSData::with_bytes(&png_bytes);
        let image = NSImage::initWithData(NSImage::alloc(), &data)
            .context("NSImage::initWithData failed")?;
        image.setSize(NSSize::new(icon_width, icon_height));
        image.setTemplate(false);

        // SAFETY: `status_item` is a live `NSStatusItem` on the main thread; `button` and
        // `setImage:` are standard AppKit methods.
        unsafe {
            let button: *mut AnyObject = msg_send![&*self.status_item, button];
            if !button.is_null() {
                let _: () = msg_send![button, setImage: &*image];
            }
        }
        Ok(())
    }

    fn set_tooltip(&self, tooltip: &str) {
        use objc2::{msg_send, runtime::AnyObject};
        use objc2_foundation::NSString;

        let text = NSString::from_str(tooltip);
        // SAFETY: `status_item` is a live `NSStatusItem` on the main thread; `button` and
        // `setToolTip:` are standard AppKit methods.
        unsafe {
            let button: *mut AnyObject = msg_send![&*self.status_item, button];
            if !button.is_null() {
                let _: () = msg_send![button, setToolTip: &*text];
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacStatusItem {
    fn drop(&mut self) {
        use objc2::{class, msg_send, runtime::AnyObject};

        // SAFETY: Removes the owned `NSStatusItem` from the shared system status bar on main thread.
        unsafe {
            let bar: *mut AnyObject = msg_send![class!(NSStatusBar), systemStatusBar];
            if !bar.is_null() {
                let _: () = msg_send![bar, removeStatusItem: &*self.status_item];
            }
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
            capture: crate::audio::Capture {
                clients: [Some("Discord".into())].into(),
                complete: true,
            },
            ..Status::default()
        };
        assert_eq!(
            usage_label("Mic", &capture.capture),
            "Mic in use by Discord"
        );
        assert_eq!(
            usage_label("Camera", &capture.capture),
            "Camera in use by Discord"
        );
    }

    #[test]
    fn idle_usage_label_reports_idle() {
        let idle = Status {
            capture: crate::audio::Capture {
                complete: true,
                ..Default::default()
            },
            ..Status::default()
        };
        assert_eq!(usage_label("Mic", &idle.capture), "Mic use: idle");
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
        visibility.set(TrayItem::CameraUse, false);
        visibility.save(&path)?;
        let restored = Visibility::load(&path)?;
        assert!(!restored.get(TrayItem::HomeAssistant));
        assert!(!restored.get(TrayItem::CameraUse));
        assert!(restored.get(TrayItem::Mqtt));
        assert!(restored.get(TrayItem::MicUse));
        assert!(!path.exists());
        Ok(())
    }
}
