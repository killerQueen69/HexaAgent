//! Frontmost application and optional window title telemetry sensor.
use super::{Message, RETAINED, apply_category, mqtt_device, mqtt_origin};
use crate::mqtt_config::{Config, Entity};
use anyhow::Result;
use rumqttc::Client;
use serde_json::json;
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_STATE_CHARS: usize = 250;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ActiveWindowSnapshot {
    pub(crate) app: Option<String>,
    pub(crate) app_id: Option<String>,
    pub(crate) title: Option<String>,
}

pub(super) struct ActiveWindowSensor {
    state_topic: String,
    worker: Option<mpsc::SyncSender<bool>>,
    poll_at: Option<Instant>,
    snapshot: ActiveWindowSnapshot,
    last_published: Option<ActiveWindowSnapshot>,
}

impl ActiveWindowSensor {
    pub(super) fn new(base: &str) -> Self {
        Self {
            state_topic: format!("{base}/active_window/state"),
            worker: None,
            poll_at: None,
            snapshot: ActiveWindowSnapshot::default(),
            last_published: None,
        }
    }

    pub(super) fn deadline(&self, active: bool) -> Option<Instant> {
        active.then_some(self.poll_at).flatten()
    }

    pub(super) fn poll_when(
        &mut self,
        enabled: bool,
        include_title: bool,
        now: Instant,
        tx: &mpsc::Sender<Message>,
    ) {
        if !enabled {
            self.poll_at = None;
            return;
        }
        if self.poll_at.is_some_and(|at| at > now) {
            return;
        }
        let worker = self.worker.get_or_insert_with(|| {
            let (trigger, rx) = mpsc::sync_channel::<bool>(1);
            let tx = tx.clone();
            std::thread::Builder::new()
                .name("active-window".into())
                .spawn(move || {
                    while let Ok(with_title) = rx.recv() {
                        if tx
                            .send(Message::ActiveWindow(read_active_window(with_title)))
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .ok();
            trigger
        });
        let _ = worker.try_send(include_title);
        self.poll_at = Some(now + POLL_INTERVAL);
    }

    pub(super) fn receive(&mut self, snapshot: ActiveWindowSnapshot) {
        self.snapshot = snapshot;
    }

    pub(super) fn clear(&mut self) {
        self.worker = None;
        self.poll_at = None;
        self.snapshot = ActiveWindowSnapshot::default();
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
        let app_enabled = cfg.exposes(Entity::ActiveWindow);
        let title_enabled = cfg.exposes(Entity::ActiveWindowTitle);

        let app_payload = if app_enabled {
            let attr_template = if title_enabled {
                "{{ {'app_id': value_json.app_id, 'window_title': value_json.title} | to_json }}"
            } else {
                "{{ {'app_id': value_json.app_id} | to_json }}"
            };
            let mut config = json!({
                "device": device,
                "origin": origin,
                "name": "Active application",
                "icon": "mdi:application",
                "unique_id": format!("hexa_agent_{node}_active_app"),
                "default_entity_id": format!("sensor.{node}_active_app"),
                "state_topic": self.state_topic,
                "value_template": "{{ value_json.app | default(none) }}",
                "json_attributes_topic": self.state_topic,
                "json_attributes_template": attr_template,
                "availability_topic": available,
                "qos": 1,
            });
            apply_category(&mut config, Entity::ActiveWindow.ha_category());
            config.to_string()
        } else {
            String::new()
        };
        client.try_publish(
            format!("homeassistant/sensor/hexa_agent_{node}_active_app/config"),
            app_payload,
            RETAINED,
        )?;

        let title_payload = if title_enabled {
            let mut config = json!({
                "device": device,
                "origin": origin,
                "name": "Active window title",
                "icon": "mdi:window-maximize",
                "unique_id": format!("hexa_agent_{node}_active_window"),
                "default_entity_id": format!("sensor.{node}_active_window"),
                "state_topic": self.state_topic,
                "value_template": "{{ value_json.title | default(none) }}",
                "json_attributes_topic": self.state_topic,
                "json_attributes_template": "{{ {'app': value_json.app, 'app_id': value_json.app_id} | to_json }}",
                "availability_topic": available,
                "qos": 1,
            });
            apply_category(&mut config, Entity::ActiveWindowTitle.ha_category());
            config.to_string()
        } else {
            String::new()
        };
        client.try_publish(
            format!("homeassistant/sensor/hexa_agent_{node}_active_window/config"),
            title_payload,
            RETAINED,
        )?;

        self.last_published = None;
        if !app_enabled && !title_enabled {
            client.try_publish(&self.state_topic, "", RETAINED)?;
        }
        Ok(())
    }

    pub(super) fn publish(
        &mut self,
        client: &Client,
        cfg: &Config,
        suppressed: bool,
    ) -> Result<()> {
        if !cfg.active_window_enabled() {
            return Ok(());
        }
        let include_title = cfg.exposes(Entity::ActiveWindowTitle);
        let effective = if suppressed {
            ActiveWindowSnapshot::default()
        } else {
            ActiveWindowSnapshot {
                app: self.snapshot.app.clone(),
                app_id: self.snapshot.app_id.clone(),
                title: include_title.then(|| self.snapshot.title.clone()).flatten(),
            }
        };
        if self.last_published.as_ref() == Some(&effective) {
            return Ok(());
        }
        let payload = json!({
            "app": effective.app,
            "app_id": effective.app_id,
            "title": effective.title,
        });
        client.try_publish(&self.state_topic, payload.to_string(), RETAINED)?;
        self.last_published = Some(effective);
        Ok(())
    }
}

fn clean_state(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(MAX_STATE_CHARS).collect();
    Some(truncated)
}

#[cfg(target_os = "macos")]
pub(crate) fn read_active_window(include_title: bool) -> ActiveWindowSnapshot {
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::NSWorkspace;

    autoreleasepool(|_| {
        let Some(front) = NSWorkspace::sharedWorkspace().frontmostApplication() else {
            return ActiveWindowSnapshot::default();
        };
        let app = front
            .localizedName()
            .and_then(|name| clean_state(&name.to_string()));
        let app_id = front
            .bundleIdentifier()
            .and_then(|id| clean_state(&id.to_string()));
        let title = if include_title {
            macos_front_window_title(front.processIdentifier())
        } else {
            None
        };
        ActiveWindowSnapshot { app, app_id, title }
    })
}

#[cfg(target_os = "macos")]
fn macos_front_window_title(pid: i32) -> Option<String> {
    use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};
    use objc2_core_graphics::{
        CGWindowListCopyWindowInfo, CGWindowListOption, kCGWindowLayer, kCGWindowName,
        kCGWindowOwnerPID,
    };
    use std::ptr::{self, NonNull};

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateApplication(pid: i32) -> *mut CFType;
        fn AXUIElementSetMessagingTimeout(element: *const CFType, seconds: f32) -> i32;
        fn AXUIElementCopyAttributeValue(
            element: *const CFType,
            attribute: *const CFString,
            value: *mut *mut CFType,
        ) -> i32;
    }

    fn ax_attr(element: &CFType, name: &str) -> Option<CFRetained<CFType>> {
        let name = CFString::from_str(name);
        let mut value = ptr::null_mut();
        // SAFETY: `element` and `name` are valid CF objects; `value` receives a +1 owned CFTypeRef.
        let status = unsafe { AXUIElementCopyAttributeValue(element, &*name, &mut value) };
        let value = NonNull::new(value).map(|ptr| {
            // SAFETY: `ptr` is a +1 owned CFTypeRef written by AXUIElementCopyAttributeValue.
            unsafe { CFRetained::from_raw(ptr) }
        });
        value.filter(|_| status == 0)
    }

    // SAFETY: AXIsProcessTrusted has no preconditions.
    if unsafe { AXIsProcessTrusted() } != 0 {
        // SAFETY: AXUIElementCreateApplication returns a +1 owned AXUIElementRef or null.
        if let Some(raw) = NonNull::new(unsafe { AXUIElementCreateApplication(pid) }) {
            // SAFETY: `raw` is a newly created +1 Core Foundation object.
            let ax_app = unsafe { CFRetained::from_raw(raw) };
            // SAFETY: `ax_app` is a valid AXUIElementRef.
            unsafe { AXUIElementSetMessagingTimeout(&*ax_app, 0.25) };
            if let Some(window) = ax_attr(&ax_app, "AXFocusedWindow")
                && let Some(title) = ax_attr(&window, "AXTitle")
                    .and_then(|value| value.downcast::<CFString>().ok())
                    .and_then(|text| clean_state(&text.to_string()))
            {
                return Some(title);
            }
        }
    }

    let visible = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        0,
    )?;
    // SAFETY: CGWindowListCopyWindowInfo returns a CFArray of CFDictionaries.
    let visible = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(visible) };
    // SAFETY: Core Graphics window info keys are immutable framework CFString constants.
    let (pid_key, layer_key, name_key) =
        unsafe { (kCGWindowOwnerPID, kCGWindowLayer, kCGWindowName) };
    for entry in visible.iter() {
        let Ok(info) = entry.downcast::<CFDictionary>() else {
            continue;
        };
        // SAFETY: Window info keys are CFStrings and values are CFType objects.
        let info = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(info) };
        let owner = info
            .get(pid_key)
            .and_then(|v| v.downcast::<CFNumber>().ok())
            .and_then(|n| n.as_i32());
        let layer = info
            .get(layer_key)
            .and_then(|v| v.downcast::<CFNumber>().ok())
            .and_then(|n| n.as_i32());
        if owner == Some(pid)
            && layer == Some(0)
            && let Some(title) = info
                .get(name_key)
                .and_then(|v| v.downcast::<CFString>().ok())
                .and_then(|s| clean_state(&s.to_string()))
        {
            return Some(title);
        }
    }
    None
}

#[cfg(windows)]
pub(crate) fn read_active_window(include_title: bool) -> ActiveWindowSnapshot {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::Path};
    use windows::Win32::{
        Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE},
        System::Threading::{
            OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
        UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId},
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an owned process handle from `OpenProcess`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    // SAFETY: GetForegroundWindow has no preconditions.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return ActiveWindowSnapshot::default();
    }
    let mut pid = 0u32;
    // SAFETY: `hwnd` is non-null and `pid` is a valid out-pointer.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    let (app, app_id) = if pid != 0 {
        // SAFETY: Limited read-only query handle closed by `HandleGuard`.
        match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(process) => {
                let _guard = HandleGuard(process);
                let mut buf = vec![0u16; 260];
                let mut path = None;
                loop {
                    let mut len = buf.len() as u32;
                    // SAFETY: `process` is valid and `buf` has `len` writable UTF-16 units.
                    let result = unsafe {
                        QueryFullProcessImageNameW(
                            process,
                            PROCESS_NAME_FORMAT(0),
                            windows::core::PWSTR(buf.as_mut_ptr()),
                            &mut len,
                        )
                    };
                    match result {
                        Ok(()) => {
                            path = Some(
                                OsString::from_wide(&buf[..len as usize])
                                    .to_string_lossy()
                                    .into_owned(),
                            );
                            break;
                        }
                        Err(error)
                            if error.code()
                                == windows::core::HRESULT::from_win32(
                                    ERROR_INSUFFICIENT_BUFFER.0,
                                )
                                && buf.len() < 32768 =>
                        {
                            buf.resize((buf.len() * 2).min(32768), 0);
                        }
                        Err(_) => break,
                    }
                }
                if let Some(full) = path {
                    let p = Path::new(&full);
                    let app = p.file_stem().and_then(|s| s.to_str()).and_then(clean_state);
                    let app_id = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .map(|s| s.to_ascii_lowercase())
                        .and_then(|s| clean_state(&s));
                    (app, app_id)
                } else {
                    (None, None)
                }
            }
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    };
    let title = if include_title {
        let mut buf = [0u16; 1024];
        // SAFETY: `hwnd` is non-null and `buf` is a valid writable UTF-16 buffer.
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) } as usize;
        clean_state(&String::from_utf16_lossy(&buf[..len]))
    } else {
        None
    };
    ActiveWindowSnapshot { app, app_id, title }
}

#[cfg(target_os = "linux")]
pub(crate) fn read_active_window(include_title: bool) -> ActiveWindowSnapshot {
    if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty())
        && let Some(snapshot) = read_x11_active_window(include_title)
    {
        return snapshot;
    }
    read_wayland_active_window(include_title).unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn read_x11_active_window(include_title: bool) -> Option<ActiveWindowSnapshot> {
    use x11rb::{
        connection::Connection,
        protocol::xproto::{AtomEnum, ConnectionExt as _},
    };

    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let active_atom = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let active_reply = conn
        .get_property(false, root, active_atom, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let window = active_reply.value32()?.next()?;
    if window == 0 {
        return Some(ActiveWindowSnapshot::default());
    }
    let wm_class = conn
        .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    let mut parts = wm_class.value.split(|b| *b == 0);
    let instance = parts
        .next()
        .and_then(|s| clean_state(&String::from_utf8_lossy(s)));
    let class = parts
        .next()
        .and_then(|s| clean_state(&String::from_utf8_lossy(s)));
    let app = class.clone().or_else(|| instance.clone());
    let app_id = instance.or(class);
    let title = if include_title {
        let net_wm_name = conn
            .intern_atom(false, b"_NET_WM_NAME")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom);
        let utf8 = conn
            .intern_atom(false, b"UTF8_STRING")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom);
        let utf8_title = net_wm_name.zip(utf8).and_then(|(prop, kind)| {
            let reply = conn
                .get_property(false, window, prop, kind, 0, 4096)
                .ok()?
                .reply()
                .ok()?;
            clean_state(&String::from_utf8_lossy(&reply.value))
        });
        utf8_title.or_else(|| {
            let reply = conn
                .get_property(false, window, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 4096)
                .ok()?
                .reply()
                .ok()?;
            clean_state(&String::from_utf8_lossy(&reply.value))
        })
    } else {
        None
    };
    Some(ActiveWindowSnapshot { app, app_id, title })
}

#[cfg(target_os = "linux")]
fn read_wayland_active_window(include_title: bool) -> Option<ActiveWindowSnapshot> {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        let out = std::process::Command::new("timeout")
            .args(["--signal=KILL", "1s", "hyprctl", "activewindow", "-j"])
            .output()
            .ok()?;
        if out.status.success() {
            return parse_hyprland_active_window(
                std::str::from_utf8(&out.stdout).ok()?,
                include_title,
            );
        }
    }
    if std::env::var_os("SWAYSOCK").is_some() {
        let out = std::process::Command::new("timeout")
            .args(["--signal=KILL", "1s", "swaymsg", "-t", "get_tree"])
            .output()
            .ok()?;
        if out.status.success() {
            return parse_sway_tree(std::str::from_utf8(&out.stdout).ok()?, include_title);
        }
    }
    None
}

#[allow(dead_code)]
fn parse_hyprland_active_window(raw: &str, include_title: bool) -> Option<ActiveWindowSnapshot> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let class = val
        .get("class")
        .and_then(|v| v.as_str())
        .and_then(clean_state);
    let initial = val
        .get("initialClass")
        .and_then(|v| v.as_str())
        .and_then(clean_state);
    let title = if include_title {
        val.get("title")
            .and_then(|v| v.as_str())
            .and_then(clean_state)
    } else {
        None
    };
    Some(ActiveWindowSnapshot {
        app: class.clone().or_else(|| initial.clone()),
        app_id: initial.or(class),
        title,
    })
}

#[allow(dead_code)]
fn parse_sway_tree(raw: &str, include_title: bool) -> Option<ActiveWindowSnapshot> {
    fn walk(node: &serde_json::Value, include_title: bool) -> Option<ActiveWindowSnapshot> {
        if node.get("focused").and_then(|v| v.as_bool()) == Some(true)
            && node.get("type").and_then(|v| v.as_str()) == Some("con")
        {
            let app_id = node
                .get("app_id")
                .and_then(|v| v.as_str())
                .and_then(clean_state)
                .or_else(|| {
                    node.get("window_properties")
                        .and_then(|wp| wp.get("class"))
                        .and_then(|v| v.as_str())
                        .and_then(clean_state)
                });
            let title = if include_title {
                node.get("name")
                    .and_then(|v| v.as_str())
                    .and_then(clean_state)
            } else {
                None
            };
            return Some(ActiveWindowSnapshot {
                app: app_id.clone(),
                app_id,
                title,
            });
        }
        for key in ["nodes", "floating_nodes"] {
            if let Some(children) = node.get(key).and_then(|v| v.as_array()) {
                for child in children {
                    if let Some(found) = walk(child, include_title) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    walk(&val, include_title)
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub(crate) fn read_active_window(_include_title: bool) -> ActiveWindowSnapshot {
    ActiveWindowSnapshot::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_state_trims_and_truncates_utf8_safely() {
        assert_eq!(clean_state("   "), None);
        assert_eq!(clean_state("  Safari  ").as_deref(), Some("Safari"));
        let long = "é".repeat(300);
        let cleaned = clean_state(&long).unwrap();
        assert_eq!(cleaned.chars().count(), MAX_STATE_CHARS);
    }

    #[test]
    fn parses_hyprland_and_sway_windows_respecting_title_privacy_toggle() {
        let hypr = r#"{"class":"firefox","initialClass":"firefox","title":"Private Tab"}"#;
        let without_title = parse_hyprland_active_window(hypr, false).unwrap();
        assert_eq!(without_title.app.as_deref(), Some("firefox"));
        assert_eq!(without_title.title, None);
        let with_title = parse_hyprland_active_window(hypr, true).unwrap();
        assert_eq!(with_title.title.as_deref(), Some("Private Tab"));

        let sway =
            r#"{"nodes":[{"type":"con","focused":true,"app_id":"Alacritty","name":"shell"}]}"#;
        let s_no_title = parse_sway_tree(sway, false).unwrap();
        assert_eq!(s_no_title.app.as_deref(), Some("Alacritty"));
        assert_eq!(s_no_title.title, None);
        let s_title = parse_sway_tree(sway, true).unwrap();
        assert_eq!(s_title.title.as_deref(), Some("shell"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_active_window_query_respects_title_toggle() {
        let snap = read_active_window(false);
        assert_eq!(snap.title, None);
    }
}
