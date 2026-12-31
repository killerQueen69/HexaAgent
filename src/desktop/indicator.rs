use super::app_icon;
use crate::{
    agent::{MqttStatus, Status},
    home_assistant::HaStatus,
    plugins::{
        PluginSnapshot,
        protocol::{PluginId, PluginTrayItem, TrayIconState},
    },
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fs,
    path::Path,
    rc::Rc,
};
use tray_icon::menu::{Menu, MenuId, MenuItem, PredefinedMenuItem, Submenu};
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

    pub(super) fn for_host_features(&self, host_features: bool) -> Self {
        if host_features {
            self.clone()
        } else {
            Self {
                mic_use: false,
                mqtt: false,
                home_assistant: false,
                camera_use: false,
            }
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

type PluginActionCb = Rc<dyn Fn(PluginId, String)>;

enum PluginTrayNode {
    Item {
        plugin_id: PluginId,
        item: MenuItem,
        action_id: Option<String>,
        keep_open: bool,
        #[cfg(target_os = "macos")]
        label: String,
        #[cfg(target_os = "macos")]
        right_label: Option<String>,
        #[cfg(target_os = "macos")]
        enabled: bool,
        #[cfg(target_os = "macos")]
        menu_index: Option<usize>,
        #[cfg(target_os = "macos")]
        keep_open_handle: Option<super::tray_drop::KeepOpenHandle>,
    },
    Submenu {
        plugin_id: PluginId,
        submenu: Submenu,
        children: Vec<PluginTrayNode>,
    },
    Separator {
        plugin_id: PluginId,
        sep: PredefinedMenuItem,
    },
}

fn populate_submenu(
    plugin_id: &PluginId,
    submenu: &Submenu,
    specs: &[PluginTrayItem],
    actions: &mut HashMap<MenuId, (PluginId, String)>,
    on_plugin_action: &PluginActionCb,
) -> Result<Vec<PluginTrayNode>> {
    for position in (0..submenu.items().len()).rev() {
        submenu.remove_at(position);
    }
    let mut children = Vec::with_capacity(specs.len());
    for child_spec in specs {
        let idx = submenu.items().len();
        let mut child = build_plugin_tray_node(plugin_id, child_spec, actions, on_plugin_action)?;
        match &mut child {
            PluginTrayNode::Item {
                item,
                keep_open,
                action_id,
                #[cfg(target_os = "macos")]
                label,
                #[cfg(target_os = "macos")]
                enabled,
                #[cfg(target_os = "macos")]
                keep_open_handle,
                ..
            } => {
                submenu.append(item)?;
                #[cfg(target_os = "macos")]
                if *keep_open {
                    use objc2::runtime::AnyObject;
                    use tray_icon::menu::ContextMenu;
                    let ns_menu = submenu.ns_menu() as *mut AnyObject;
                    let pid = plugin_id.clone();
                    let aid = action_id.clone();
                    let cb = Rc::clone(on_plugin_action);
                    *keep_open_handle = super::tray_drop::attach_keep_open_view(
                        ns_menu,
                        idx,
                        label,
                        *enabled && aid.is_some(),
                        move || {
                            if let Some(a) = &aid {
                                cb(pid.clone(), a.clone());
                            }
                        },
                    );
                }
                #[cfg(not(target_os = "macos"))]
                let _ = (idx, keep_open, action_id);
            }
            PluginTrayNode::Submenu { submenu: sub, .. } => submenu.append(sub)?,
            PluginTrayNode::Separator { sep, .. } => submenu.append(sep)?,
        }
        children.push(child);
    }
    Ok(children)
}

fn build_plugin_tray_node(
    plugin_id: &PluginId,
    spec: &PluginTrayItem,
    actions: &mut HashMap<MenuId, (PluginId, String)>,
    on_plugin_action: &PluginActionCb,
) -> Result<PluginTrayNode> {
    if spec.separator {
        return Ok(PluginTrayNode::Separator {
            plugin_id: plugin_id.clone(),
            sep: PredefinedMenuItem::separator(),
        });
    }
    if !spec.children.is_empty() {
        let submenu = Submenu::new(&spec.label, spec.enabled);
        let children = populate_submenu(
            plugin_id,
            &submenu,
            &spec.children,
            actions,
            on_plugin_action,
        )?;
        return Ok(PluginTrayNode::Submenu {
            plugin_id: plugin_id.clone(),
            submenu,
            children,
        });
    }
    let text = format_plugin_tray_text(&spec.label, spec.right_label.as_deref());
    let enabled = spec.enabled && spec.action_id.is_some();
    let item = MenuItem::new(&text, enabled, None);
    if let Some(action_id) = &spec.action_id {
        actions.insert(item.id().clone(), (plugin_id.clone(), action_id.clone()));
    }
    Ok(PluginTrayNode::Item {
        plugin_id: plugin_id.clone(),
        item,
        action_id: spec.action_id.clone(),
        keep_open: spec.keep_open,
        #[cfg(target_os = "macos")]
        label: spec.label.clone(),
        #[cfg(target_os = "macos")]
        right_label: spec.right_label.clone(),
        #[cfg(target_os = "macos")]
        enabled: spec.enabled,
        #[cfg(target_os = "macos")]
        menu_index: None,
        #[cfg(target_os = "macos")]
        keep_open_handle: None,
    })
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
    plugin_nodes: RefCell<Vec<PluginTrayNode>>,
    plugin_actions: RefCell<HashMap<MenuId, (PluginId, String)>>,
    last_plugin_specs: RefCell<Vec<(PluginId, Vec<PluginTrayItem>)>>,
    on_plugin_action: PluginActionCb,
    #[cfg(target_os = "macos")]
    last_status_texts: RefCell<(String, &'static str, &'static str, String)>,
    #[cfg(windows)]
    tray_drop: RefCell<super::windows_tray_drop::WinTrayDrop>,
    #[cfg(has_ui_probe)]
    probe_auto_close_menu_ms: Cell<Option<u64>>,
}

impl Indicator {
    pub(super) fn new(
        visibility: Visibility,
        on_drop: impl Fn(Vec<String>) + Send + Sync + 'static,
        on_plugin_action: impl Fn(PluginId, String) + 'static,
    ) -> Result<Self> {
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
            let item = MacStatusItem::new(
                &menu,
                "HexaAgent",
                TrayIconState::Normal,
                false,
                false,
                on_drop,
            )?;
            wake_macos();
            item
        };
        #[cfg(not(target_os = "macos"))]
        let icon = {
            #[cfg(not(windows))]
            let _ = on_drop;
            TrayIconBuilder::new()
                .with_menu(Box::new(menu.clone()))
                .with_tooltip("HexaAgent")
                .with_icon(tray_icon(TrayIconState::Normal, false, false)?)
                .build()?
        };
        #[cfg(windows)]
        let tray_drop = RefCell::new(super::windows_tray_drop::WinTrayDrop::new(
            icon.window_handle() as isize,
            on_drop,
        ));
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
            plugin_nodes: RefCell::new(Vec::new()),
            plugin_actions: RefCell::new(HashMap::new()),
            last_plugin_specs: RefCell::new(Vec::new()),
            on_plugin_action: Rc::new(on_plugin_action),
            #[cfg(target_os = "macos")]
            last_status_texts: RefCell::new((String::new(), "", "", String::new())),
            #[cfg(windows)]
            tray_drop,
            #[cfg(has_ui_probe)]
            probe_auto_close_menu_ms: Cell::new(None),
        };
        tray.rebuild_menu(&visibility, (false, false, false))?;
        Ok(tray)
    }

    pub(super) fn set_visibility(&self, visibility: &Visibility) -> Result<()> {
        *self.visibility.borrow_mut() = visibility.clone();
        self.rebuild_menu(visibility, self.error_rows.get())
    }

    pub(super) fn pop_up_menu(&self) {
        #[cfg(target_os = "macos")]
        {
            self.icon.pop_up_menu();
            #[cfg(has_ui_probe)]
            if let Some(ms) = self.probe_auto_close_menu_ms.get() {
                self.icon.schedule_cancel_menu(ms);
            }
        }
        #[cfg(windows)]
        {
            use tray_icon::menu::ContextMenu;
            let hwnd = self.icon.window_handle() as isize;
            // SAFETY: `hwnd` is the live tray-icon window owned by `self.icon` on the main thread.
            unsafe {
                self.menu.show_context_menu_for_hwnd(hwnd, None);
            }
        }
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_tray_info(&self) -> serde_json::Value {
        fn item_json(item: &PluginTrayItem) -> serde_json::Value {
            serde_json::json!({
                "label": item.label,
                "right_label": item.right_label,
                "enabled": item.enabled,
                "separator": item.separator,
                "keep_open": item.keep_open,
                "action_id": item.action_id,
                "children": item.children.iter().map(item_json).collect::<Vec<_>>(),
            })
        }

        let specs = self.last_plugin_specs.borrow();
        let plugins: Vec<serde_json::Value> = specs
            .iter()
            .map(|(pid, items)| {
                serde_json::json!({
                    "plugin_id": pid.as_str(),
                    "items": items.iter().map(item_json).collect::<Vec<_>>(),
                })
            })
            .collect();
        #[cfg(target_os = "macos")]
        let (drop_enabled, helper_alive, helper_pid, helper_hovered) =
            self.icon.probe_drop_status();
        #[cfg(not(target_os = "macos"))]
        let (drop_enabled, helper_alive, helper_pid, helper_hovered) =
            (false, false, Option::<u32>::None, false);

        serde_json::json!({
            "menu_item_count": self.menu.items().len(),
            "plugin_actions_count": self.plugin_actions.borrow().len(),
            "drop_enabled": drop_enabled,
            "drop_helper": {
                "alive": helper_alive,
                "pid": helper_pid,
                "hovered": helper_hovered,
            },
            "plugins": plugins,
        })
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_find_plugin_action(&self, plugin_id: &str, action_id: &str) -> bool {
        fn has_action(items: &[PluginTrayItem], target: &str) -> bool {
            items.iter().any(|it| {
                it.action_id.as_deref() == Some(target) || has_action(&it.children, target)
            })
        }
        self.last_plugin_specs
            .borrow()
            .iter()
            .any(|(pid, items)| pid.as_str() == plugin_id && has_action(items, action_id))
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_set_auto_close_menu_ms(&self, ms: Option<u64>) {
        self.probe_auto_close_menu_ms.set(ms);
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_open_menu(&self, auto_close_ms: Option<u64>) {
        #[cfg(target_os = "macos")]
        {
            self.icon.pop_up_menu();
            if let Some(ms) = auto_close_ms.or_else(|| self.probe_auto_close_menu_ms.get()) {
                self.icon.schedule_cancel_menu(ms);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = auto_close_ms;
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_close_menu(&self) {
        #[cfg(target_os = "macos")]
        self.icon.cancel_menu();
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_open_drop_box(
        &self,
        count: usize,
        hovered: bool,
        keep_open: bool,
    ) -> std::result::Result<serde_json::Value, String> {
        #[cfg(target_os = "macos")]
        {
            let (pid, x, y, w, h) = self.icon.probe_open_drop_box(count, hovered, keep_open)?;
            Ok(serde_json::json!({
                "pid": pid,
                "frame": { "x": x, "y": y, "w": w, "h": h },
                "hovered": hovered,
                "keep_open": keep_open,
            }))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (count, hovered, keep_open);
            Err("tray drop box is macOS-only".into())
        }
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_hover_drop_box(&self, hovered: bool) -> std::result::Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            self.icon
                .probe_send_drop_box(if hovered { "HOVER 1" } else { "HOVER 0" })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = hovered;
            Err("tray drop box is macOS-only".into())
        }
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_drop_via_box(&self, paths: &[String]) -> std::result::Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let json = serde_json::to_string(paths)
                .map_err(|e| format!("failed to serialize paths: {e}"))?;
            self.icon.probe_send_drop_box(&format!("DROP {json}"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = paths;
            Err("tray drop box is macOS-only".into())
        }
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_close_drop_box(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.icon.probe_close_drop_box()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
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

        let drop_enabled = snapshots.iter().any(|s| {
            s.has_capability("tray") && s.has_capability("dropzone") && s.tray_drop_enabled
        });
        #[cfg(target_os = "macos")]
        self.icon.set_drop_enabled(drop_enabled);
        #[cfg(windows)]
        self.tray_drop.borrow_mut().set_enabled(drop_enabled);
        #[cfg(not(any(target_os = "macos", windows)))]
        let _ = drop_enabled;

        let desired: Vec<(PluginId, Vec<PluginTrayItem>)> = snapshots
            .iter()
            .filter(|s| s.has_capability("tray"))
            .filter_map(|s| {
                let items: Vec<PluginTrayItem> =
                    s.effective_tray_items().into_iter().cloned().collect();
                (!items.is_empty()).then(|| (s.id.clone(), items))
            })
            .collect();

        if *self.last_plugin_specs.borrow() == desired {
            return Ok(());
        }

        let flat_desired: Vec<(&PluginId, &PluginTrayItem)> = desired
            .iter()
            .flat_map(|(pid, items)| items.iter().map(move |item| (pid, item)))
            .collect();

        // Update leaf items and submenus in-place when top-level slots match so an open
        // submenu (e.g. LocalSend during Refresh Devices) stays open and updates live.
        let same_top_slots = {
            let nodes = self.plugin_nodes.borrow();
            nodes.len() == flat_desired.len()
                && nodes
                    .iter()
                    .zip(flat_desired.iter())
                    .all(|(node, (pid, spec))| match node {
                        PluginTrayNode::Item {
                            plugin_id,
                            keep_open,
                            ..
                        } => {
                            plugin_id == *pid
                                && !spec.separator
                                && spec.children.is_empty()
                                && *keep_open == spec.keep_open
                        }
                        PluginTrayNode::Submenu { plugin_id, .. } => {
                            plugin_id == *pid && !spec.separator && !spec.children.is_empty()
                        }
                        PluginTrayNode::Separator { plugin_id, .. } => {
                            plugin_id == *pid && spec.separator
                        }
                    })
        };

        if same_top_slots {
            let mut next_actions = HashMap::new();
            {
                let mut nodes = self.plugin_nodes.borrow_mut();
                for (node, (pid, spec)) in nodes.iter_mut().zip(flat_desired.iter()) {
                    match node {
                        PluginTrayNode::Item {
                            item,
                            action_id,
                            #[cfg(target_os = "macos")]
                            label,
                            #[cfg(target_os = "macos")]
                            right_label,
                            #[cfg(target_os = "macos")]
                            enabled,
                            #[cfg(target_os = "macos")]
                            keep_open_handle,
                            ..
                        } => {
                            let text =
                                format_plugin_tray_text(&spec.label, spec.right_label.as_deref());
                            let is_enabled = spec.enabled && spec.action_id.is_some();
                            item.set_text(&text);
                            item.set_enabled(is_enabled);
                            *action_id = spec.action_id.clone();
                            if let Some(aid) = &spec.action_id {
                                next_actions
                                    .insert(item.id().clone(), ((*pid).clone(), aid.clone()));
                            }
                            #[cfg(target_os = "macos")]
                            {
                                *label = spec.label.clone();
                                *right_label = spec.right_label.clone();
                                *enabled = spec.enabled;
                                if let Some(handle) = keep_open_handle {
                                    handle.update(&spec.label, is_enabled);
                                }
                            }
                        }
                        PluginTrayNode::Submenu {
                            submenu, children, ..
                        } => {
                            submenu.set_text(&spec.label);
                            submenu.set_enabled(spec.enabled);
                            let same_children = children.len() == spec.children.len()
                                && children.iter().zip(spec.children.iter()).all(
                                    |(c, s)| match c {
                                        PluginTrayNode::Item { keep_open, .. } => {
                                            !s.separator
                                                && s.children.is_empty()
                                                && *keep_open == s.keep_open
                                        }
                                        PluginTrayNode::Submenu { .. } => {
                                            !s.separator && !s.children.is_empty()
                                        }
                                        PluginTrayNode::Separator { .. } => s.separator,
                                    },
                                );
                            if same_children {
                                for (child, cspec) in children.iter_mut().zip(spec.children.iter())
                                {
                                    match child {
                                        PluginTrayNode::Item {
                                            item,
                                            action_id,
                                            #[cfg(target_os = "macos")]
                                            label,
                                            #[cfg(target_os = "macos")]
                                            right_label,
                                            #[cfg(target_os = "macos")]
                                            enabled,
                                            #[cfg(target_os = "macos")]
                                            keep_open_handle,
                                            ..
                                        } => {
                                            let text = format_plugin_tray_text(
                                                &cspec.label,
                                                cspec.right_label.as_deref(),
                                            );
                                            let is_enabled =
                                                cspec.enabled && cspec.action_id.is_some();
                                            item.set_text(&text);
                                            item.set_enabled(is_enabled);
                                            *action_id = cspec.action_id.clone();
                                            if let Some(aid) = &cspec.action_id {
                                                next_actions.insert(
                                                    item.id().clone(),
                                                    ((*pid).clone(), aid.clone()),
                                                );
                                            }
                                            #[cfg(target_os = "macos")]
                                            {
                                                *label = cspec.label.clone();
                                                *right_label = cspec.right_label.clone();
                                                *enabled = cspec.enabled;
                                                if let Some(handle) = keep_open_handle {
                                                    handle.update(&cspec.label, is_enabled);
                                                }
                                            }
                                        }
                                        PluginTrayNode::Submenu {
                                            submenu: sub,
                                            children: sub_children,
                                            ..
                                        } => {
                                            sub.set_text(&cspec.label);
                                            sub.set_enabled(cspec.enabled);
                                            *sub_children = populate_submenu(
                                                pid,
                                                sub,
                                                &cspec.children,
                                                &mut next_actions,
                                                &self.on_plugin_action,
                                            )?;
                                        }
                                        PluginTrayNode::Separator { .. } => {}
                                    }
                                }
                            } else {
                                *children = populate_submenu(
                                    pid,
                                    submenu,
                                    &spec.children,
                                    &mut next_actions,
                                    &self.on_plugin_action,
                                )?;
                            }
                        }
                        PluginTrayNode::Separator { .. } => {}
                    }
                }
            }
            *self.plugin_actions.borrow_mut() = next_actions;
            *self.last_plugin_specs.borrow_mut() = desired;
            #[cfg(target_os = "macos")]
            self.align_macos_plugin_rows();
            return Ok(());
        }

        let mut next_nodes = Vec::new();
        let mut next_actions = HashMap::new();
        for (pid, items) in &desired {
            for spec in items {
                next_nodes.push(build_plugin_tray_node(
                    pid,
                    spec,
                    &mut next_actions,
                    &self.on_plugin_action,
                )?);
            }
        }
        *self.plugin_nodes.borrow_mut() = next_nodes;
        *self.plugin_actions.borrow_mut() = next_actions;
        *self.last_plugin_specs.borrow_mut() = desired;
        self.rebuild_menu(visibility, self.error_rows.get())
    }

    pub(super) fn plugin_action_for_menu_id(&self, id: &MenuId) -> Option<(PluginId, String)> {
        self.plugin_actions.borrow().get(id).cloned()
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
            let mut nodes = self.plugin_nodes.borrow_mut();
            if !nodes.is_empty() {
                for node in nodes.iter_mut() {
                    let idx = self.menu.items().len();
                    match node {
                        PluginTrayNode::Item {
                            plugin_id,
                            item,
                            action_id,
                            keep_open,
                            #[cfg(target_os = "macos")]
                            label,
                            #[cfg(target_os = "macos")]
                            enabled,
                            #[cfg(target_os = "macos")]
                            menu_index,
                            #[cfg(target_os = "macos")]
                            keep_open_handle,
                            ..
                        } => {
                            self.menu.append(item)?;
                            #[cfg(target_os = "macos")]
                            {
                                *menu_index = Some(idx);
                                if *keep_open {
                                    use objc2::runtime::AnyObject;
                                    use tray_icon::menu::ContextMenu;
                                    let ns_menu = self.menu.ns_menu() as *mut AnyObject;
                                    let pid = plugin_id.clone();
                                    let aid = action_id.clone();
                                    let cb = Rc::clone(&self.on_plugin_action);
                                    *keep_open_handle = super::tray_drop::attach_keep_open_view(
                                        ns_menu,
                                        idx,
                                        label,
                                        *enabled && aid.is_some(),
                                        move || {
                                            if let Some(a) = &aid {
                                                cb(pid.clone(), a.clone());
                                            }
                                        },
                                    );
                                } else {
                                    *keep_open_handle = None;
                                }
                            }
                            #[cfg(not(target_os = "macos"))]
                            let _ = (idx, plugin_id, action_id, keep_open);
                        }
                        PluginTrayNode::Submenu { submenu, .. } => {
                            self.menu.append(submenu)?;
                        }
                        PluginTrayNode::Separator { sep, .. } => {
                            self.menu.append(sep)?;
                        }
                    }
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
        let mqtt_text = mqtt_label(s.mqtt);
        let ha_text = ha_label(s.ha);
        let camera_text = usage_label("Camera", &s.camera);
        self.capture.set_text(&capture);
        self.mqtt.set_text(mqtt_text);
        self.ha.set_text(ha_text);
        self.camera_use.set_text(&camera_text);
        let errors = (
            mqtt_has_error(s.mqtt),
            ha_has_error(s.ha),
            mqtt_has_error(s.mqtt) || ha_has_error(s.ha),
        );
        let rebuilt = if errors != self.error_rows.get() {
            self.rebuild_menu(visibility, errors)?;
            true
        } else {
            false
        };
        self.quit.set_enabled(true);
        #[cfg(target_os = "macos")]
        {
            let next_texts = (capture.clone(), mqtt_text, ha_text, camera_text);
            let mut prev = self.last_status_texts.borrow_mut();
            let changed = *prev != next_texts;
            if changed {
                *prev = next_texts;
            }
            drop(prev);
            if changed && !rebuilt {
                self.align_macos_plugin_rows();
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = rebuilt;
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
        let nodes = self.plugin_nodes.borrow();
        if nodes.is_empty() {
            return;
        }
        align_macos_menu_right_labels(&self.menu, &nodes);
    }
}
#[cfg(not(target_os = "macos"))]
fn tray_icon(state: TrayIconState, mic_active: bool, camera_active: bool) -> Result<Icon> {
    let (rgba, width, height) = app_icon::tray_rgba(state, mic_active, camera_active)?;
    Ok(Icon::from_rgba(rgba, width, height)?)
}
#[cfg(target_os = "macos")]
fn align_macos_menu_right_labels(menu: &Menu, nodes: &[PluginTrayNode]) {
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
    objc2::rc::autoreleasepool(|_| {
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
            let empty_str = NSString::from_str("");
            let mut any_tab_right = false;
            for node in nodes {
                if let PluginTrayNode::Item {
                    label,
                    menu_index: Some(idx),
                    right_label,
                    keep_open,
                    ..
                } = node
                    && !keep_open
                    && (*idx as isize) < count
                {
                    let item: *mut AnyObject = msg_send![ns_menu, itemAtIndex: *idx as isize];
                    if item.is_null() {
                        continue;
                    }
                    let _: () = msg_send![item, setAttributedTitle: nil];
                    if let Some(right) = right_label
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        if !right.chars().any(|c| c.is_ascii_alphanumeric()) {
                            // Symbol glyph (e.g. HexaFlow pause/play): place in the native
                            // key-equivalent trailing column so it aligns flush with submenu `>`
                            // chevrons across all menu widths.
                            let clean_title = NSString::from_str(label);
                            let key_eq = NSString::from_str(right);
                            let _: () = msg_send![item, setTitle: &*clean_title];
                            let _: () = msg_send![item, setKeyEquivalent: &*key_eq];
                            let _: () = msg_send![item, setKeyEquivalentModifierMask: 0usize];
                        } else {
                            let _: () = msg_send![item, setKeyEquivalent: &*empty_str];
                            any_tab_right = true;
                        }
                    } else {
                        let _: () = msg_send![item, setKeyEquivalent: &*empty_str];
                    }
                }
            }
            if !any_tab_right {
                return;
            }
            let Some(font): Option<Retained<AnyObject>> =
                msg_send![class!(NSFont), menuFontOfSize: 0.0f64]
            else {
                return;
            };
            let font_attrs =
                NSDictionary::<NSString, AnyObject>::from_slices(&[&*font_key], &[&*font]);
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

            for node in nodes {
                let PluginTrayNode::Item {
                    label,
                    right_label,
                    menu_index: Some(idx),
                    keep_open,
                    ..
                } = node
                else {
                    continue;
                };
                if *keep_open || (*idx as isize) >= count {
                    continue;
                }
                let Some(right) = right_label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.chars().any(|c| c.is_ascii_alphanumeric()))
                else {
                    continue;
                };
                let item: *mut AnyObject = msg_send![ns_menu, itemAtIndex: *idx as isize];
                if item.is_null() {
                    continue;
                }
                let min_text = NSString::from_str(&format!("{label}  {right}"));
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
                let title = NSString::from_str(&format!("{label}\t{right}"));
                let attr_alloc: Allocated<AnyObject> = msg_send![class!(NSAttributedString), alloc];
                let attr_title: Retained<AnyObject> =
                    msg_send![attr_alloc, initWithString: &*title, attributes: &*attrs];
                let _: () = msg_send![item, setAttributedTitle: &*attr_title];
            }
        }
    });
}
#[cfg(target_os = "macos")]
struct MacStatusItem {
    status_item: objc2::rc::Retained<objc2::runtime::AnyObject>,
    tray_drop: RefCell<super::tray_drop::MacTrayDrop>,
}

#[cfg(target_os = "macos")]
impl MacStatusItem {
    fn new(
        menu: &Menu,
        tooltip: &str,
        state: TrayIconState,
        mic_active: bool,
        camera_active: bool,
        on_drop: impl Fn(Vec<String>) + Send + Sync + 'static,
    ) -> Result<Self> {
        use anyhow::Context;
        use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};
        use tray_icon::menu::ContextMenu;

        const NS_VARIABLE_STATUS_ITEM_LENGTH: f64 = -1.0;

        // SAFETY: Called on the main thread; creates a standard AppKit `NSStatusItem` with no
        // custom click-intercepting subviews so `NSStatusBarButton` handles clicks natively across
        // all displays/Spaces.
        let status_item: Retained<AnyObject> = unsafe {
            let bar: *mut AnyObject = msg_send![class!(NSStatusBar), systemStatusBar];
            let item: Option<Retained<AnyObject>> =
                msg_send![bar, statusItemWithLength: NS_VARIABLE_STATUS_ITEM_LENGTH];
            item.context("NSStatusBar.systemStatusBar returned nil status item")?
        };
        let tray_drop = RefCell::new(super::tray_drop::MacTrayDrop::new(
            status_item.clone(),
            on_drop,
        ));
        let this = Self {
            status_item,
            tray_drop,
        };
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

    fn set_drop_enabled(&self, enabled: bool) {
        self.tray_drop.borrow_mut().set_enabled(enabled);
    }

    fn pop_up_menu(&self) {
        super::tray_drop::pop_up_status_menu(self.status_item.clone());
    }

    #[cfg(has_ui_probe)]
    fn cancel_menu(&self) {
        super::tray_drop::cancel_status_menu(&self.status_item);
    }

    #[cfg(has_ui_probe)]
    fn schedule_cancel_menu(&self, delay_ms: u64) {
        super::tray_drop::schedule_cancel_status_menu(self.status_item.clone(), delay_ms);
    }

    #[cfg(has_ui_probe)]
    fn probe_drop_status(&self) -> (bool, bool, Option<u32>, bool) {
        self.tray_drop.borrow().probe_status()
    }

    #[cfg(has_ui_probe)]
    fn probe_open_drop_box(
        &self,
        count: usize,
        hovered: bool,
        keep_open: bool,
    ) -> std::result::Result<(u32, f64, f64, f64, f64), String> {
        self.tray_drop
            .borrow()
            .probe_open_helper(count, hovered, keep_open)
    }

    #[cfg(has_ui_probe)]
    fn probe_send_drop_box(&self, line: &str) -> std::result::Result<(), String> {
        self.tray_drop.borrow().probe_send_helper(line)
    }

    #[cfg(has_ui_probe)]
    fn probe_close_drop_box(&self) -> bool {
        self.tray_drop.borrow().probe_close_helper()
    }

    fn set_icon(&self, state: TrayIconState, mic_active: bool, camera_active: bool) -> Result<()> {
        use anyhow::Context;
        use objc2::{AnyThread, msg_send, runtime::AnyObject};
        use objc2_app_kit::NSImage;
        use objc2_foundation::{NSData, NSSize};

        let icon_height: f64 = 18.0;
        let (rgba, width, height) = app_icon::tray_rgba(state, mic_active, camera_active)?;
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&rgba)?;
        }
        let png_bytes: &[u8] = &encoded;
        let icon_width = (width as f64) / (height as f64 / icon_height);

        objc2::rc::autoreleasepool(|_| -> Result<()> {
            let data = NSData::with_bytes(png_bytes);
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
        })
    }

    fn set_tooltip(&self, tooltip: &str) {
        use objc2::{msg_send, runtime::AnyObject};
        use objc2_foundation::NSString;

        objc2::rc::autoreleasepool(|_| {
            let text = NSString::from_str(tooltip);
            // SAFETY: `status_item` is a live `NSStatusItem` on the main thread; `button` and
            // `setToolTip:` are standard AppKit methods.
            unsafe {
                let button: *mut AnyObject = msg_send![&*self.status_item, button];
                if !button.is_null() {
                    let _: () = msg_send![button, setToolTip: &*text];
                }
            }
        });
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacStatusItem {
    fn drop(&mut self) {
        use objc2::{class, msg_send, runtime::AnyObject};

        self.tray_drop.borrow_mut().set_enabled(false);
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
