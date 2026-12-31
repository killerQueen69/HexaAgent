mod runtime;

#[cfg(windows)]
use self::runtime::notification_state;
#[cfg(target_os = "linux")]
use self::runtime::spawn_linux_reexec;
use self::runtime::{
    HaJob, SetupViewInput, UiResources, default_settings_page, exposure, focus_active_dialog,
    load_theme_mode, login_row, open_setup_dialog, run_ha_actions, save_theme_mode, setup_view,
    test_ha_connection,
};
#[cfg(target_os = "macos")]
use super::dialog_canvas;
#[cfg(any(windows, target_os = "linux"))]
use super::login_startup;
#[cfg(target_os = "macos")]
use super::setup_dialog::NotificationState;
#[cfg(windows)]
use super::windows_shortcut;
use super::{
    commands_dialog::{self, Choice as CommandsChoice},
    dialog_canvas::ThemeMode,
    file_picker,
    ha_dialog::{self, Choice as HaChoice},
    indicator::Indicator,
    mqtt_dialog::{self, Choice as MqttChoice, Dialog},
    notifications::{
        LocalAction, LocalNotification, NotificationCategory, NotificationPreferences,
        NotificationTracker, Notifications, build_plugin_notification,
        parse_plugin_notification_id,
    },
    power_permissions,
    recorder::{Choice, Recorder},
    setup_dialog::{self, Action as SetupAction, Page as SetupPage, PluginUiAction},
    share_menu,
    shortcut::{Shortcut, apply_ha, shortcut_problem},
    wake_adapter,
};
#[cfg(target_os = "macos")]
use super::{macos_setup, notifications::NotificationSetup};
use crate::{
    agent::{
        self, Command, InboundNotification, Message, MqttStatus, NotificationActionEvent,
        RemoteActionEvent, Status,
    },
    home_assistant::{self, Entity, Settings as HaSettings},
    logging::log,
    mqtt_config::Config,
    plugins::{
        PluginManager,
        catalog::{self as plugin_catalog, CatalogPlugin},
        protocol::{HostMessage, PluginId, PluginMessage},
        supervisor::PluginEvent,
    },
    shortcut_config::{self, HaBinding},
};
use anyhow::{Context, Result};
use global_hotkey::GlobalHotKeyEvent;
#[cfg(windows)]
use global_hotkey::HotKeyState;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use tao::{
    event::{Event, StartCause, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowId,
};
use tray_icon::menu::MenuEvent;

pub(super) enum PendingPermission {
    Lock(&'static str),
    #[cfg(target_os = "macos")]
    Media(&'static str),
}

pub(super) enum UiEvent {
    Status(Status),
    #[cfg(target_os = "macos")]
    CheckNotifications,
    #[cfg(target_os = "macos")]
    NotificationSetup(NotificationSetup),
    #[cfg(target_os = "macos")]
    Permissions(WindowId, Option<bool>, Option<bool>),
    Menu(MenuEvent),
    TrayDrop(Vec<String>),
    SharePaths(Vec<String>),
    PluginTrayAction(PluginId, String),
    Hotkey(GlobalHotKeyEvent),
    HaEntities(WindowId, u64, Result<Vec<Entity>, String>),
    HaAction(u64, String),
    InboundNotification(InboundNotification),
    LocalAction(LocalAction),
    RemoteAction(RemoteActionEvent),
    WakeMac(WindowId, String),
    MqttSave(
        WindowId,
        Result<(Config, Option<PendingPermission>, Option<String>), String>,
    ),
    CommandTest(WindowId, u64, String, Result<(), String>),
    CommandsSave(WindowId, Result<(Config, String), String>),
    Plugin(PluginId, PluginEvent),
    PluginNotificationAction(NotificationActionEvent),
    PluginHaCommand(PluginId, String, String),
    PluginPickedPaths(PluginId, String, Vec<PathBuf>),
    PluginCatalogLoaded(Result<Vec<CatalogPlugin>, String>),
    PluginInstalled(PluginId, Result<(), String>),
    Stopped,
    Failed(String),
    Restart(String),
    Focus,
    UpgradeHandoff,
    #[cfg(unix)]
    Shutdown,
    #[cfg(target_os = "linux")]
    BinaryReplaced(PathBuf),
    #[cfg(has_ui_probe)]
    UiProbe(super::ui_probe::ProbeRequest),
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim_linux_heap() {
    // SAFETY: `malloc_trim(0)` is safe to call at any time to release free heap pages.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim_linux_heap() {}

fn sync_share_menu_state(
    last_synced: &mut Option<bool>,
    plugin_manager: &PluginManager,
    config_path: &std::path::Path,
    #[cfg(target_os = "linux")] desktop: bool,
) {
    let enabled = plugin_manager.has_enabled_share_plugin();
    if *last_synced == Some(enabled) {
        return;
    }
    *last_synced = Some(enabled);
    if let Err(err) = share_menu::sync(
        enabled,
        config_path,
        #[cfg(target_os = "linux")]
        desktop,
    ) {
        log(config_path, &format!("OS share menu sync failed: {err:#}"));
    }
}

pub(super) fn run(
    path: PathBuf,
    background: bool,
    initial_share: Vec<String>,
    #[cfg(target_os = "linux")] desktop: bool,
) -> Result<()> {
    let mut builder = EventLoopBuilder::<UiEvent>::with_user_event();
    #[cfg(windows)]
    let hotkey_proxy = {
        use tao::platform::windows::EventLoopBuilderExtWindows;
        let proxy = std::rc::Rc::new(std::cell::OnceCell::<
            tao::event_loop::EventLoopProxy<UiEvent>,
        >::new());
        let destination = proxy.clone();
        builder.with_msg_hook(move |message| {
            // SAFETY: Tao passes the current `MSG` pointer to the hook. Ignore all messages except its thread's WM_HOTKEY.
            let Some(id) = (unsafe { windows_shortcut::message_id(message) }) else {
                return false;
            };
            if let Some(proxy) = destination.get() {
                let _ = proxy.send_event(UiEvent::Hotkey(GlobalHotKeyEvent {
                    id,
                    state: HotKeyState::Pressed,
                }));
            }
            true
        });
        proxy
    };
    #[cfg(target_os = "macos")]
    dialog_canvas::disable_macos_autofill();
    #[allow(unused_mut)]
    let mut event_loop = builder.build();
    let instance_proxy = event_loop.create_proxy();
    let upgrade_requested = Arc::new(AtomicBool::new(false));
    let upgrade_flag = Arc::clone(&upgrade_requested);
    let (mut instance_guard, _upgraded) =
        match crate::instance::acquire(&path, &initial_share, move |event| {
            let ui = match event {
                crate::instance::ControlEvent::Focus => UiEvent::Focus,
                crate::instance::ControlEvent::Share(paths) => UiEvent::SharePaths(paths),
                crate::instance::ControlEvent::UpgradeHandoff => {
                    upgrade_flag.store(true, Ordering::SeqCst);
                    UiEvent::UpgradeHandoff
                }
                #[cfg(target_os = "linux")]
                crate::instance::ControlEvent::BinaryReplaced(exe) => UiEvent::BinaryReplaced(exe),
            };
            let _ = instance_proxy.send_event(ui);
        }) {
            Ok(crate::instance::AcquireOutcome::Acquired { guard, upgraded }) => {
                (Some(guard), upgraded)
            }
            Ok(crate::instance::AcquireOutcome::AlreadyRunning) => return Ok(()),
            Err(error) => {
                log(&path, &format!("Instance lock failed: {error:#}"));
                return Err(error);
            }
        };
    #[cfg(target_os = "linux")]
    let mut pending_reexec: Option<PathBuf> = None;
    #[cfg(windows)]
    let _ = hotkey_proxy.set(event_loop.create_proxy());
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
        event_loop.set_activate_ignoring_other_apps(false);
    }
    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(move |e| {
        let _ = proxy.send_event(UiEvent::Menu(e));
    }));
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let proxy = event_loop.create_proxy();
        GlobalHotKeyEvent::set_event_handler(Some(move |e| {
            let _ = proxy.send_event(UiEvent::Hotkey(e));
        }));
    }
    #[cfg(unix)]
    super::unix_signal::install(event_loop.create_proxy(), UiEvent::Shutdown);
    #[cfg(has_ui_probe)]
    super::ui_probe::maybe_start(event_loop.create_proxy());
    let setup_proxy = event_loop.create_proxy();
    let (tx, rx) = mpsc::channel::<Message>();
    let worker_tx = tx.clone();
    let proxy = event_loop.create_proxy();
    let worker_path = path.clone();
    let mut worker = Some((rx, worker_tx, proxy, worker_path));
    let mut indicator: Option<Indicator> = None;
    let mut shortcut: Option<Shortcut> = None;
    let mut shortcut_issue = None;
    let mut status = Status::default();
    let mut failed = false;
    let mut recorder: Option<Recorder> = None;
    let mut mqtt_dialog: Option<Dialog> = None;
    let mut commands_dialog: Option<commands_dialog::Dialog> = None;
    let mut ha_dialog: Option<ha_dialog::Dialog> = None;
    let mut ha_feedback = String::new();
    let mut ha_check = None;
    let mut setup_cmd_test_request = 0u64;
    let mut theme_mode = match load_theme_mode(&path) {
        Ok(mode) => mode,
        Err(error) => {
            log(
                &path,
                &format!("Theme preference could not be read: {error:#}"),
            );
            ThemeMode::System
        }
    };
    let ha_settings = match HaSettings::load(&path) {
        Ok(settings) => settings,
        Err(error) => {
            log(
                &path,
                &format!("Home Assistant settings could not be read: {error:#}"),
            );
            ha_feedback = "Could not read Home Assistant settings.".into();
            HaSettings::default()
        }
    };
    let config = Config::load(&path).unwrap_or_default();
    let mut exposure_settings = exposure(&config);
    let mut tray_visibility = match super::indicator::Visibility::load(&path) {
        Ok(visibility) => visibility,
        Err(error) => {
            log(
                &path,
                &format!("Tray settings could not be read: {error:#}"),
            );
            super::indicator::Visibility::default()
        }
    };
    let mut ha_settings = Arc::new(ha_settings);
    let mut ha_bindings = match shortcut_config::load_ha(&path) {
        Ok(bindings) => Some(bindings),
        Err(error) => {
            log(
                &path,
                &format!("Home Assistant shortcuts could not be read: {error:#}"),
            );
            ha_feedback = "Could not read saved Home Assistant shortcuts.".into();
            None
        }
    };
    enum RecordingTarget {
        Ha(Option<usize>, HaBinding),
        Plugin(crate::plugins::protocol::PluginId, String),
    }
    let mut recording_target: Option<RecordingTarget> = None;
    let ha_generation = Arc::new(AtomicU64::new(0));
    let ha_proxy = event_loop.create_proxy();
    let mqtt_proxy = event_loop.create_proxy();
    let plugin_proxy = event_loop.create_proxy();
    let mut plugin_manager = PluginManager::new(path.clone(), move |id, ev| {
        let _ = plugin_proxy.send_event(UiEvent::Plugin(id, ev));
    });
    let ha_jobs = run_ha_actions(ha_proxy.clone(), ha_generation.clone());
    let mut notifications: Option<Notifications> = None;
    let mut setup: Option<setup_dialog::Dialog> = None;
    let setup_seen = path.with_file_name("setup-seen");
    let already_configured = path.exists() || path.with_file_name("home-assistant.json").exists();
    let first_launch =
        !background && initial_share.is_empty() && !setup_seen.exists() && !already_configured;
    let mut pending_share_paths: Vec<String> = initial_share;
    let mut share_menu_synced: Option<bool> = None;
    #[cfg(target_os = "macos")]
    let _mac_services_guard = {
        let services_proxy = event_loop.create_proxy();
        share_menu::install_services_provider(move |paths| {
            let _ = services_proxy.send_event(UiEvent::SharePaths(paths));
        })
    };
    let mut notification_prefs = match NotificationPreferences::load(&path) {
        Ok(prefs) => prefs,
        Err(error) => {
            log(
                &path,
                &format!("Could not read notification preferences: {error:#}"),
            );
            NotificationPreferences::default()
        }
    };
    let mut notification_tracker = NotificationTracker::default();
    let mut received_status = false;
    let mut quit_deadline: Option<Instant> = None;
    #[cfg(has_ui_probe)]
    let mut plugin_event_seq: u64 = 0;
    let mut had_dialog = false;
    #[cfg(target_os = "macos")]
    let mut dock_visible = false;
    event_loop.run(move |event, target, flow| {
        *flow = ControlFlow::Wait;
        (|| {
        match event {
            Event::NewEvents(StartCause::Init) => {
                if upgrade_requested.load(Ordering::SeqCst) {
                    log(&path, "Handing off cleanly for in-place upgrade");
                    instance_guard.take();
                    *flow = ControlFlow::Exit;
                    return;
                }
                let effective_tray =
                    tray_visibility.for_host_features(exposure_settings.host_features);
                let drop_proxy = setup_proxy.clone();
                let action_proxy = setup_proxy.clone();
                match Indicator::new(
                    effective_tray.clone(),
                    move |paths| {
                        let _ = drop_proxy.send_event(UiEvent::TrayDrop(paths));
                    },
                    move |plugin_id, action_id| {
                        let _ = action_proxy
                            .send_event(UiEvent::PluginTrayAction(plugin_id, action_id));
                    },
                ) {
                    Ok(t) => {
                        let _ = t.sync_plugin_tray(&plugin_manager.snapshots(), &effective_tray);
                        indicator = Some(t);
                    }
                    Err(e) => {
                        log(&path, &format!("Indicator startup failed: {e:#}"));
                        instance_guard.take();
                        *flow = ControlFlow::ExitWithCode(1);
                        return;
                    }
                }
                if config.host_features && home_assistant::wake_registration::is_configured(&path) {
                    let config_path = path.clone();
                    let tx = tx.clone();
                    if let Err(error) = thread::Builder::new()
                        .name("home-assistant-wake".into())
                        .spawn(move || {
                            if let Err(error) = home_assistant::wake_registration::sync_saved(&config_path) {
                                log(&config_path, &format!("Home Assistant Wake setup: {error:#}"));
                            }
                            let _ = tx.send(Message::RefreshDiscovery);
                        })
                    {
                        log(&path, &format!("Could not start Home Assistant Wake setup: {error}"));
                    }
                }
                #[cfg(target_os = "macos")]
                if config.host_features && config.exposes(crate::mqtt_config::Entity::Network) {
                    agent::request_macos_location_if_needed();
                }
                #[cfg(target_os = "macos")]
                if config.host_features {
                    let config_path = path.clone();
                    let upgraded = _upgraded;
                    let needs_device_control = config.remote_lock == Some(true)
                        || crate::mqtt_config::Entity::MEDIA_KEY_CONTROLS
                            .into_iter()
                            .any(|entity| config.exposes(entity))
                        || config.exposes(crate::mqtt_config::Entity::ActiveWindow);
                    let _ = thread::Builder::new()
                        .name("macos-device-control".into())
                        .spawn(move || {
                            macos_setup::reconcile_device_control_on_startup(
                                &config_path,
                                upgraded,
                                already_configured,
                                needs_device_control,
                            );
                        });
                }
                match Notifications::new(&path) {
                    Ok(center) => {
                        let action_tx = tx.clone();
                        let plugin_notif_proxy = setup_proxy.clone();
                        center.set_action_handler(Arc::new(move |event| {
                            if parse_plugin_notification_id(&event.notification_id).is_some() {
                                let _ = plugin_notif_proxy
                                    .send_event(UiEvent::PluginNotificationAction(event));
                            } else {
                                let _ = action_tx.send(Message::NotificationAction(event));
                            }
                        }));
                        let local_proxy = setup_proxy.clone();
                        center.set_local_action_handler(Arc::new(move |action| {
                            let _ = local_proxy.send_event(UiEvent::LocalAction(action));
                        }));
                        notifications = Some(center);
                    }
                    Err(e) => log(&path, &format!("Notification setup failed: {e:#}")),
                }
                plugin_manager.set_ha_features(config.host_features);
                plugin_manager.rescan(true);
                sync_plugin_ha_lifecycle(&plugin_manager, &tx);
                sync_share_menu_state(
                    &mut share_menu_synced,
                    &plugin_manager,
                    &path,
                    #[cfg(target_os = "linux")]
                    desktop,
                );
                if !pending_share_paths.is_empty() {
                    let initial = std::mem::take(&mut pending_share_paths);
                    let _ = setup_proxy.send_event(UiEvent::SharePaths(initial));
                }
                {
                    #[cfg(target_os = "linux")]
                    let shortcut_available = {
                        use tao::platform::unix::EventLoopWindowTargetExtUnix;
                        !target.is_wayland()
                            && std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland")
                    };
                    #[cfg(not(target_os = "linux"))]
                    let shortcut_available = true;
                    if !shortcut_available {
                        shortcut_issue = Some("Requires an X11 session");
                    } else {
                        match Shortcut::new() {
                            Ok(mut h) => {
                                if let Some(bindings) = &ha_bindings {
                                    for binding in bindings {
                                        if let Err(error) = h.replace_ha(None, Some(binding.clone())) {
                                            ha_feedback = "Some Home Assistant shortcuts conflict.".into();
                                            log(&path, &format!("Home Assistant shortcut startup failed: {error:#}"));
                                        }
                                    }
                                }
                                shortcut = Some(h);
                            }
                            Err(e) => {
                                log(
                                    &path,
                                    &format!("Global shortcut initialization failed: {e:#}"),
                                );
                            }
                        }
                    }
                }
                if first_launch {
                    let view = setup_view(SetupViewInput {
                        status: None,
                        failed: false,
                        notification_prefs,
                        notifications: notifications.as_ref(),
                        ha_bindings: ha_bindings.clone().unwrap_or_default(),
                        ha_shortcuts_available: shortcut.is_some() && ha_bindings.is_some(),
                        ha_settings: &ha_settings,
                        ha_feedback: &ha_feedback,
                        exposure: &exposure_settings,
                        ha_check,
                        tray: tray_visibility.clone(),
                        plugins: plugin_manager.snapshots(),
                        #[cfg(target_os = "linux")]
                        desktop,
                    });
                    open_setup_dialog(
                        &mut setup,
                        target,
                        view,
                        SetupPage::Welcome,
                        theme_mode,
                        &path,
                        "setup",
                    );
                }
                if let Some((rx, tx, proxy, path)) = worker.take() {
                    thread::spawn(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            agent::run(
                                &path,
                                rx,
                                tx,
                                |s| { let _ = proxy.send_event(UiEvent::Status(s)); },
                                |alert| {
                                    let _ = proxy.send_event(UiEvent::InboundNotification(alert));
                                },
                                |remote| {
                                    let _ = proxy.send_event(UiEvent::RemoteAction(remote));
                                },
                                |pid, eid, payload| {
                                    let _ = proxy.send_event(UiEvent::PluginHaCommand(
                                        pid, eid, payload,
                                    ));
                                },
                            )
                        }));
                        let event = match result {
                            Ok(Ok(())) => UiEvent::Stopped,
                            Ok(Err(e)) if e.is::<agent::StartupStateError>() => {
                                UiEvent::Failed(format!("{e:#}"))
                            }
                            Ok(Err(e)) => UiEvent::Restart(format!("{e:#}")),
                            Err(_) => UiEvent::Restart("Audio/MQTT worker panicked".into()),
                        };
                        let _ = proxy.send_event(event);
                    });
                }
            }
            Event::UserEvent(UiEvent::Status(s)) => {
                #[cfg(any(target_os = "macos", windows))]
                if s.suspended && !status.suspended
                    && let Some(center) = &notifications {
                        center.clear();
                    }
                let previous = received_status.then_some(&status);
                if let Some(center) = &notifications {
                    for alert in notification_tracker.on_status(previous, &s, notification_prefs) {
                        if let Err(e) = center.show_local(&alert) {
                            log(&path, &format!("Notification failed: {e:#}"));
                        }
                    }
                }
                if let Some(dialog) = &mut setup {
                    dialog.view.status = Some(s.clone());
                    dialog.window.request_redraw();
                }
                let effective_tray =
                    tray_visibility.for_host_features(exposure_settings.host_features);
                if let Some(t) = &indicator
                    && let Err(e) = t.update(&s, previous, &effective_tray) {
                        log(&path, &format!("Indicator update failed: {e:#}"));
                        t.indicator_failed();
                        return;
                    }
                status = s;
                if !received_status {
                    received_status = true;
                    if setup.is_none()
                        && mqtt_dialog.is_none()
                        && commands_dialog.is_none()
                        && ha_dialog.is_none()
                        && recorder.is_none()
                    {
                        trim_linux_heap();
                    }
                }
            }
            Event::UserEvent(UiEvent::InboundNotification(alert)) => {
                if let Some(center) = &notifications {
                    if let Err(error) = center.show_inbound(&alert) {
                        log(
                            &path,
                            &format!("Inbound notification failed: {error:#}"),
                        );
                    }
                } else {
                    if let Some(file) = &alert.image_path {
                        let _ = std::fs::remove_file(file);
                    }
                    log(
                        &path,
                        "Inbound notification dropped: desktop notifications are unavailable",
                    );
                }
            }
            Event::UserEvent(UiEvent::RemoteAction(remote)) => {
                if let Some(center) = &notifications
                    && let Some(alert) =
                        notification_tracker.on_remote_action(&remote, notification_prefs)
                    && let Err(error) = center.show_local(&alert)
                {
                    log(&path, &format!("Remote action notification failed: {error:#}"));
                }
            }
            Event::UserEvent(UiEvent::Plugin(plugin_id, event)) => {
                #[cfg(has_ui_probe)]
                {
                    plugin_event_seq = plugin_event_seq.wrapping_add(1);
                }
                let was_exit = matches!(event, PluginEvent::Exited { .. })
                    && plugin_manager.is_current_generation(&plugin_id, &event);
                if was_exit {
                    let _ = tx.send(Message::PluginHaRemove(plugin_id.clone()));
                    if let Some(h) = shortcut.as_mut() {
                        h.clear_plugin_hotkeys(&plugin_id);
                    }
                }
                let mut sync_tray = was_exit;
                let mut open_tray_menu = false;
                if let Some(msg) = plugin_manager.handle_event(&plugin_id, event) {
                    match msg {
                        PluginMessage::Notify {
                            id,
                            title,
                            message,
                            sound,
                            actions,
                        } => {
                            if notification_prefs.allows(NotificationCategory::Plugins)
                                && let Some(center) = &notifications
                            {
                                let alert = build_plugin_notification(
                                    &plugin_id,
                                    &id,
                                    title,
                                    message,
                                    sound,
                                    actions,
                                );
                                if let Err(error) = center.show_inbound(&alert) {
                                    log(
                                        &path,
                                        &format!("Plugin notification failed: {error:#}"),
                                    );
                                }
                            }
                        }
                        PluginMessage::ClipboardSet { text } => {
                            if let Err(err) =
                                arboard::Clipboard::new().and_then(|mut c| c.set_text(text))
                            {
                                log(&path, &format!("Plugin clipboard_set failed: {err}"));
                            }
                        }
                        PluginMessage::ClipboardGet { req_id } => {
                            let text = arboard::Clipboard::new()
                                .and_then(|mut c| c.get_text())
                                .unwrap_or_default();
                            if let Err(err) = plugin_manager
                                .send(&plugin_id, &HostMessage::ClipboardValue { req_id, text })
                            {
                                log(&path, &format!("Plugin clipboard_value send failed: {err:#}"));
                            }
                        }
                        PluginMessage::OpenPath { path: target_path } => {
                            if let Err(err) =
                                crate::logging::open_path(std::path::Path::new(&target_path))
                            {
                                log(&path, &format!("Plugin open_path failed: {err:#}"));
                            }
                        }
                        PluginMessage::OpenUrl { url } => {
                            if let Err(err) = agent::open_url(&url) {
                                log(&path, &format!("Plugin open_url failed: {err:#}"));
                            }
                        }
                        PluginMessage::HaRegister {
                            entities,
                            plugin_switch,
                        } => {
                            match plugin_manager.set_ha_plugin_switch(&plugin_id, plugin_switch) {
                                Ok(true) => sync_plugin_ha_lifecycle(&plugin_manager, &tx),
                                Ok(false) => {}
                                Err(err) => log(
                                    &path,
                                    &format!("Plugin HA switch preference save failed: {err:#}"),
                                ),
                            }
                            let _ = tx.send(Message::PluginHaRegister(plugin_id.clone(), entities));
                        }
                        PluginMessage::HaState { id, state } => {
                            let _ = tx.send(Message::PluginHaState(plugin_id.clone(), id, state));
                        }
                        PluginMessage::Tray { open_menu, .. } => {
                            sync_tray = true;
                            if open_menu {
                                open_tray_menu = true;
                            }
                        }
                        PluginMessage::RegisterHotkey { id, chord } => {
                            if plugin_manager.has_capability(&plugin_id, "hotkey") {
                                let (ok, error) = match shortcut.as_mut() {
                                    Some(h) => match h.set_plugin_hotkey(&plugin_id, &id, &chord) {
                                        Ok(()) => (true, String::new()),
                                        Err(err) => (false, shortcut_problem(&err)),
                                    },
                                    None => (false, "Shortcuts unavailable".into()),
                                };
                                let _ = plugin_manager.send(
                                    &plugin_id,
                                    &HostMessage::HotkeyResult { id, ok, error },
                                );
                            }
                        }
                        PluginMessage::RecordHotkey { id, current, title } => {
                            if plugin_manager.has_capability(&plugin_id, "hotkey")
                                && recorder.is_none()
                                && let Some(setup_dlg) = setup.as_ref()
                            {
                                if shortcut.is_none() {
                                    let _ = plugin_manager.send(
                                        &plugin_id,
                                        &HostMessage::HotkeyResult {
                                            id,
                                            ok: false,
                                            error: "Shortcuts unavailable".into(),
                                        },
                                    );
                                } else {
                                    let win_title = if title.trim().is_empty() {
                                        "Record shortcut"
                                    } else {
                                        title.trim()
                                    };
                                    let editor = Recorder::new(
                                        setup_dlg.window.clone(),
                                        &current,
                                        win_title,
                                        theme_mode,
                                        setup_dlg.is_focused(),
                                    );
                                    recording_target =
                                        Some(RecordingTarget::Plugin(plugin_id.clone(), id));
                                    recorder = Some(editor);
                                }
                            }
                        }
                        PluginMessage::Ready { .. } => {
                            if plugin_manager.has_capability(&plugin_id, "ha_api") {
                                let _ = plugin_manager.send(
                                    &plugin_id,
                                    &HostMessage::HaConfig {
                                        url: ha_settings.url.clone(),
                                        token: ha_settings.token.clone(),
                                    },
                                );
                            }
                            if !pending_share_paths.is_empty()
                                && plugin_manager
                                    .share_target()
                                    .is_some_and(|(_, pid, _, _)| pid == plugin_id)
                            {
                                let paths = std::mem::take(&mut pending_share_paths);
                                if let Err(err) = plugin_manager
                                    .send(&plugin_id, &HostMessage::Share { paths })
                                {
                                    log(
                                        &path,
                                        &format!("Plugin '{plugin_id}' share delivery failed: {err:#}"),
                                    );
                                }
                            }
                        }
                        PluginMessage::Status { .. }
                        | PluginMessage::Ui { .. } => {}
                    }
                }
                let snaps = plugin_manager.snapshots();
                if sync_tray
                    && let Some(tray) = &indicator
                {
                    let effective_tray =
                        tray_visibility.for_host_features(exposure_settings.host_features);
                    if let Err(err) = tray.sync_plugin_tray(&snaps, &effective_tray) {
                        log(&path, &format!("Plugin tray update failed: {err:#}"));
                    }
                    if open_tray_menu {
                        tray.pop_up_menu();
                    }
                }
                if let Some(dialog) = &mut setup {
                    let setup_active = recorder.is_none()
                        && ha_dialog.is_none()
                        && mqtt_dialog.is_none()
                        && commands_dialog.is_none();
                    dialog.update_plugins(snaps, setup_active);
                }
            }
            Event::UserEvent(UiEvent::PluginNotificationAction(event)) => {
                if let Some((plugin_id, notif_id)) =
                    parse_plugin_notification_id(&event.notification_id)
                {
                    let is_body_click = event.event_type == "action"
                        && matches!(event.action_id.as_deref(), None | Some("default"));
                    if is_body_click {
                        let snaps = plugin_manager.snapshots();
                        if let Some(idx) = snaps.iter().position(|p| p.id == plugin_id) {
                            let page = SetupPage::Plugin(idx);
                            if let Some(dialog) = &mut setup {
                                if mqtt_dialog.as_ref().is_some_and(Dialog::is_saving) {
                                    dialog.update_plugins(snaps, false);
                                    dialog.show();
                                } else {
                                    let had_subview = recorder.take().is_some()
                                        | ha_dialog.take().is_some()
                                        | mqtt_dialog.take().is_some()
                                        | commands_dialog.take().is_some();
                                    recording_target.take();
                                    dialog.update_plugins(snaps, true);
                                    if had_subview {
                                        dialog.restore_window();
                                    }
                                    dialog.navigate(page);
                                }
                            } else {
                                let view = setup_view(SetupViewInput {
                                    status: received_status.then(|| status.clone()),
                                    failed,
                                    notification_prefs,
                                    notifications: notifications.as_ref(),
                                    ha_bindings: ha_bindings.clone().unwrap_or_default(),
                                    ha_shortcuts_available: shortcut.is_some()
                                        && ha_bindings.is_some(),
                                    ha_settings: &ha_settings,
                                    ha_feedback: &ha_feedback,
                                    exposure: &exposure_settings,
                                    ha_check,
                                    tray: tray_visibility.clone(),
                                    plugins: snaps,
                                    #[cfg(target_os = "linux")]
                                    desktop,
                                });
                                open_setup_dialog(
                                    &mut setup,
                                    target,
                                    view,
                                    page,
                                    theme_mode,
                                    &path,
                                    "settings",
                                );
                            }
                        }
                    }
                    let action_id = event
                        .action_id
                        .unwrap_or_else(|| event.event_type.to_owned());
                    if let Err(err) = plugin_manager.send(
                        &plugin_id,
                        &HostMessage::NotifyAction {
                            id: notif_id,
                            action_id,
                        },
                    ) {
                        log(&path, &format!("Plugin notify_action failed: {err:#}"));
                    }
                }
            }
            Event::UserEvent(UiEvent::PluginHaCommand(plugin_id, entity_id, payload)) => {
                if entity_id == "plugin_enabled" {
                    let enabled = matches!(
                        payload.trim().to_ascii_lowercase().as_str(),
                        "on" | "true" | "1"
                    );
                    match plugin_manager.set_enabled_by_id(&plugin_id, enabled) {
                        Ok(stopped_id) => {
                            if let Some(sid) = stopped_id {
                                let _ = tx.send(Message::PluginHaRemove(sid));
                            }
                            sync_plugin_ha_lifecycle(&plugin_manager, &tx);
                            sync_share_menu_state(
                                &mut share_menu_synced,
                                &plugin_manager,
                                &path,
                                #[cfg(target_os = "linux")]
                                desktop,
                            );
                            let snaps = plugin_manager.snapshots();
                            if let Some(tray) = &indicator {
                                let _ = tray.sync_plugin_tray(&snaps, &tray_visibility);
                            }
                            if let Some(dialog) = &mut setup {
                                let setup_active = recorder.is_none()
                                    && ha_dialog.is_none()
                                    && mqtt_dialog.is_none()
                                    && commands_dialog.is_none();
                                dialog.update_plugins(snaps, setup_active);
                            }
                        }
                        Err(err) => {
                            log(&path, &format!("Plugin HA enable toggle failed: {err:#}"));
                        }
                    }
                } else if let Err(err) = plugin_manager.send(
                    &plugin_id,
                    &HostMessage::HaCommand {
                        id: entity_id,
                        payload,
                    },
                ) {
                    log(&path, &format!("Plugin ha_command failed: {err:#}"));
                }
            }
            Event::UserEvent(UiEvent::PluginPickedPaths(plugin_id, picker_id, paths)) => {
                if !paths.is_empty() {
                    let strings = paths
                        .into_iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect();
                    if let Err(err) = plugin_manager.send(
                        &plugin_id,
                        &HostMessage::PickedPaths {
                            id: picker_id,
                            paths: strings,
                        },
                    ) {
                        log(&path, &format!("Plugin picked_paths failed: {err:#}"));
                    }
                }
            }
            Event::UserEvent(UiEvent::PluginCatalogLoaded(result)) => {
                if let Some(dialog) = &mut setup {
                    if let Err(ref err) = result {
                        log(&path, &format!("Plugin catalog fetch failed: {err}"));
                    }
                    dialog.view.plugin_catalog = Some(result);
                    dialog.window.request_redraw();
                }
            }
            Event::UserEvent(UiEvent::PluginInstalled(plugin_id, result)) => {
                if let Some(dialog) = &mut setup {
                    dialog.view.installing_plugin = None;
                }
                match result {
                    Ok(()) => {
                        for removed_id in plugin_manager.rescan(true) {
                            let _ = tx.send(Message::PluginHaRemove(removed_id));
                        }
                        sync_plugin_ha_lifecycle(&plugin_manager, &tx);
                        sync_share_menu_state(
                            &mut share_menu_synced,
                            &plugin_manager,
                            &path,
                            #[cfg(target_os = "linux")]
                            desktop,
                        );
                        let snaps = plugin_manager.snapshots();
                        if let Some(tray) = &indicator {
                            let _ = tray.sync_plugin_tray(&snaps, &tray_visibility);
                        }
                        if let Some(dialog) = &mut setup {
                            let setup_active = recorder.is_none()
                                && ha_dialog.is_none()
                                && mqtt_dialog.is_none()
                                && commands_dialog.is_none();
                            dialog.update_plugins(snaps, setup_active);
                            dialog.feedback(format!("Installed plugin '{plugin_id}'."));
                        }
                    }
                    Err(err) => {
                        log(&path, &format!("Plugin '{plugin_id}' install failed: {err}"));
                        if let Some(dialog) = &mut setup {
                            dialog.feedback(format!("Install failed: {err}"));
                        }
                    }
                }
            }
            Event::UserEvent(UiEvent::LocalAction(action)) => {
                match action {
                    LocalAction::CancelShutdown => {
                        let _ = tx.send(Message::Local(Command::CancelShutdown));
                    }
                    LocalAction::OpenSettingsNetwork => {
                        let page = SetupPage::Network;
                        if let Some(dialog) = &mut setup {
                            if mqtt_dialog.as_ref().is_some_and(Dialog::is_saving) {
                                dialog.show();
                            } else {
                                let had_subview = recorder.take().is_some()
                                    | ha_dialog.take().is_some()
                                    | mqtt_dialog.take().is_some()
                                    | commands_dialog.take().is_some();
                                recording_target.take();
                                if had_subview {
                                    dialog.restore_window();
                                }
                                dialog.navigate(page);
                            }
                        } else {
                            let view = setup_view(SetupViewInput {
                                status: received_status.then(|| status.clone()),
                                failed,
                                notification_prefs,
                                notifications: notifications.as_ref(),
                                ha_bindings: ha_bindings.clone().unwrap_or_default(),
                                ha_shortcuts_available: shortcut.is_some() && ha_bindings.is_some(),
                                ha_settings: &ha_settings,
                                ha_feedback: &ha_feedback,
                                exposure: &exposure_settings,
                                ha_check,
                                tray: tray_visibility.clone(),
                                plugins: plugin_manager.snapshots(),
                                #[cfg(target_os = "linux")]
                                desktop,
                            });
                            open_setup_dialog(
                                &mut setup,
                                target,
                                view,
                                page,
                                theme_mode,
                                &path,
                                "settings",
                            );
                        }
                    }
                }
            }
            #[cfg(target_os = "macos")]
            Event::UserEvent(UiEvent::CheckNotifications) => {
                if let Some(center) = &notifications {
                    let proxy = setup_proxy.clone();
                    center.setup_status(move |status| {
                        let _ = proxy.send_event(UiEvent::NotificationSetup(status));
                    });
                }
            }
            #[cfg(target_os = "macos")]
            Event::UserEvent(UiEvent::NotificationSetup(status)) => {
                if let Some(dialog) = &mut setup {
                    dialog.view.notification = match status {
                        NotificationSetup::Ready => NotificationState::Available,
                        NotificationSetup::Ask => NotificationState::Ask,
                        NotificationSetup::Off => NotificationState::SystemOff,
                        NotificationSetup::BannersOff => NotificationState::BannersOff,
                        NotificationSetup::Unknown => NotificationState::SystemUnknown,
                    };
                    dialog.window.request_redraw();
                }
            }
            #[cfg(target_os = "macos")]
            Event::UserEvent(UiEvent::Permissions(window, media, automation)) => {
                if let Some(dialog) = setup.as_mut().filter(|d| d.window.id() == window) {
                    dialog.view.media_permission = media;
                    dialog.view.automation_permission = automation;
                    dialog.window.request_redraw();
                }
            }
            Event::Opened { urls } => {
                let paths = share_menu::extract_share_paths_from_urls(&urls);
                if !paths.is_empty() {
                    let _ = setup_proxy.send_event(UiEvent::SharePaths(paths));
                }
            }
            Event::UserEvent(UiEvent::SharePaths(paths)) => {
                if paths.is_empty() {
                    return;
                }
                let mut target_page = SetupPage::Plugins;
                let mut notice_msg: Option<String> = None;
                if let Some((idx, pid, enabled, is_ready)) = plugin_manager.share_target() {
                    target_page = SetupPage::Plugin(idx);
                    if !enabled {
                        if let Err(err) = plugin_manager.set_enabled(idx, true) {
                            log(
                                &path,
                                &format!("Could not enable plugin '{pid}' for share: {err:#}"),
                            );
                        } else {
                            sync_plugin_ha_lifecycle(&plugin_manager, &tx);
                            sync_share_menu_state(
                                &mut share_menu_synced,
                                &plugin_manager,
                                &path,
                                #[cfg(target_os = "linux")]
                                desktop,
                            );
                        }
                        pending_share_paths.extend(paths);
                    } else if is_ready {
                        if let Err(err) = plugin_manager.send(&pid, &HostMessage::Share { paths }) {
                            log(&path, &format!("Plugin '{pid}' share failed: {err:#}"));
                        }
                    } else {
                        pending_share_paths.extend(paths);
                    }
                } else {
                    notice_msg = Some("Install LocalSend to share files and folders.".into());
                }
                let snaps = plugin_manager.snapshots();
                if let Some(tray) = &indicator {
                    let effective_tray =
                        tray_visibility.for_host_features(exposure_settings.host_features);
                    let _ = tray.sync_plugin_tray(&snaps, &effective_tray);
                }
                if let Some(dialog) = &mut setup {
                    if mqtt_dialog.as_ref().is_some_and(Dialog::is_saving) {
                        dialog.update_plugins(snaps, false);
                        dialog.show();
                    } else {
                        let had_subview = recorder.take().is_some()
                            | ha_dialog.take().is_some()
                            | mqtt_dialog.take().is_some()
                            | commands_dialog.take().is_some();
                        recording_target.take();
                        dialog.update_plugins(snaps, true);
                        if had_subview {
                            dialog.restore_window();
                        }
                        dialog.navigate(target_page);
                    }
                    if let Some(msg) = notice_msg {
                        dialog.feedback(msg);
                    }
                } else {
                    let view = setup_view(SetupViewInput {
                        status: received_status.then(|| status.clone()),
                        failed,
                        notification_prefs,
                        notifications: notifications.as_ref(),
                        ha_bindings: ha_bindings.clone().unwrap_or_default(),
                        ha_shortcuts_available: shortcut.is_some() && ha_bindings.is_some(),
                        ha_settings: &ha_settings,
                        ha_feedback: &ha_feedback,
                        exposure: &exposure_settings,
                        ha_check,
                        tray: tray_visibility.clone(),
                        plugins: snaps,
                        #[cfg(target_os = "linux")]
                        desktop,
                    });
                    open_setup_dialog(
                        &mut setup,
                        target,
                        view,
                        target_page,
                        theme_mode,
                        &path,
                        "share",
                    );
                    if let (Some(dialog), Some(msg)) = (&mut setup, notice_msg) {
                        dialog.feedback(msg);
                    }
                }
            }
            Event::UserEvent(UiEvent::TrayDrop(paths)) => {
                if !paths.is_empty()
                    && let Some(plugin_id) = plugin_manager.tray_drop_target_id()
                    && let Err(err) =
                        plugin_manager.send(&plugin_id, &HostMessage::TrayDrop { paths })
                {
                    log(
                        &path,
                        &format!("Plugin '{plugin_id}' tray drop failed: {err:#}"),
                    );
                }
            }
            Event::UserEvent(UiEvent::PluginTrayAction(plugin_id, action_id)) => {
                if let Err(err) =
                    plugin_manager.send(&plugin_id, &HostMessage::Action { id: action_id })
                {
                    log(
                        &path,
                        &format!("Plugin '{plugin_id}' tray action failed: {err:#}"),
                    );
                }
            }
            Event::UserEvent(UiEvent::Menu(e)) => {
                if let Some(t) = &indicator {
                    if e.id == t.open_log.id() {
                        if let Err(error) = crate::logging::open_log(&path) {
                            log(&path, &format!("Could not open agent.log: {error:#}"));
                        }
                        return;
                    }
                    if let Some((plugin_id, action_id)) = t.plugin_action_for_menu_id(&e.id) {
                        if let Err(err) =
                            plugin_manager.send(&plugin_id, &HostMessage::Action { id: action_id })
                        {
                            log(
                                &path,
                                &format!("Plugin '{plugin_id}' tray action failed: {err:#}"),
                            );
                        }
                        return;
                    }
                    if e.id == t.settings.id() {
                        if !focus_active_dialog(&setup) {
                            let snaps = plugin_manager.snapshots();
                            let page =
                                default_settings_page(exposure_settings.host_features, &snaps);
                            let view = setup_view(SetupViewInput {
                                status: received_status.then(|| status.clone()),
                                failed,
                                notification_prefs,
                                notifications: notifications.as_ref(),
                                ha_bindings: ha_bindings.clone().unwrap_or_default(),
                                ha_shortcuts_available: shortcut.is_some() && ha_bindings.is_some(),
                                ha_settings: &ha_settings,
                                ha_feedback: &ha_feedback,
                                exposure: &exposure_settings,
                                ha_check,
                                tray: tray_visibility.clone(),
                                plugins: snaps,
                                #[cfg(target_os = "linux")]
                                desktop,
                            });
                            open_setup_dialog(
                                &mut setup,
                                target,
                                view,
                                page,
                                theme_mode,
                                &path,
                                "settings",
                            );
                        }
                        return;
                    }
                    if e.id == t.quit.id() && failed {
                        UiResources {
                            recorder: &mut recorder,
                            mqtt_dialog: &mut mqtt_dialog,
                            commands_dialog: &mut commands_dialog,
                            ha_dialog: &mut ha_dialog,
                            setup: &mut setup,
                            shortcut: &mut shortcut,
                            indicator: &mut indicator,
                            instance_guard: &mut instance_guard,
                            plugin_manager: &mut plugin_manager,
                        }
                        .teardown();
                        *flow = ControlFlow::ExitWithCode(1);
                        return;
                    }
                    if !failed && e.id == t.quit.id() {
                        let c = Command::Quit;
                        {
                            if matches!(c, Command::Quit) {
                                if tx.send(Message::Local(c)).is_err() {
                                    UiResources {
                                        recorder: &mut recorder,
                                        mqtt_dialog: &mut mqtt_dialog,
                                        commands_dialog: &mut commands_dialog,
                                        ha_dialog: &mut ha_dialog,
                                        setup: &mut setup,
                                        shortcut: &mut shortcut,
                                        indicator: &mut indicator,
                                        instance_guard: &mut instance_guard,
                                        plugin_manager: &mut plugin_manager,
                                    }
                                    .teardown();
                                    *flow = ControlFlow::Exit;
                                    return;
                                }
                                quit_deadline
                                    .get_or_insert_with(|| Instant::now() + Duration::from_secs(3));
                            } else {
                                let _ = tx.send(Message::Local(c));
                            }
                        }
                    }
                }
            }
            Event::UserEvent(UiEvent::Hotkey(e)) => {
                if let Some(h) = shortcut.as_mut() {
                    let ha = h.pressed_ha(e);
                    let plugin_hk = h.pressed_plugin(e);
                    if let Some(r) = recorder.as_mut() {
                        // The system may deliver a registered chord here instead of
                        // forwarding it to the recorder window.
                        if r.is_focused()
                            && let Some(binding) = ha
                        {
                            r.record(binding.chord);
                        }
                    } else if !failed
                        && mqtt_dialog.is_none()
                        && commands_dialog.is_none()
                        && ha_dialog.is_none()
                    {
                        if let Some((plugin_id, id)) = plugin_hk {
                            let _ = plugin_manager.send(&plugin_id, &HostMessage::HotkeyPressed { id });
                        } else if exposure_settings.host_features
                            && let Some(binding) = ha
                        {
                            let generation = ha_generation.load(Ordering::Relaxed);
                            let job = HaJob {
                                generation,
                                deadline: Instant::now() + Duration::from_secs(1),
                                wall_deadline: SystemTime::now() + Duration::from_secs(1),
                                settings: ha_settings.clone(),
                                binding,
                            };
                            if ha_jobs.try_send(job).is_err() {
                                let _ = ha_proxy.send_event(UiEvent::HaAction(
                                    generation,
                                    "Home Assistant shortcuts are busy.".into(),
                                ));
                            }
                        }
                    }
                }
            }
            Event::UserEvent(UiEvent::HaEntities(window, request, result)) => {
                if let Some(dialog) = &mut ha_dialog
                    && dialog.window.id() == window
                        && let Some(connected) = dialog.test_result(request, result) {
                            ha_check = Some(connected);
                            if let Some(setup) = &mut setup {
                                setup.view.ha_check = ha_check;
                                setup.window.request_redraw();
                            }
                        }
            }
            Event::UserEvent(UiEvent::HaAction(generation, message))
                if ha_generation.load(Ordering::Relaxed) == generation =>
            {
                if let Some(center) = &notifications
                    && let Some(alert) =
                        notification_tracker.on_ha_shortcut(&message, notification_prefs)
                    && let Err(error) = center.show_local(&alert)
                {
                    log(&path, &format!("Home Assistant notification failed: {error:#}"));
                }
                if let Some(dialog) = &mut ha_dialog {
                    dialog.message(&message);
                }
                ha_feedback = message.chars().take(46).collect();
                if let Some(dialog) = &mut setup {
                    dialog.view.ha_feedback.clone_from(&ha_feedback);
                    dialog.window.request_redraw();
                }
            }
            Event::WindowEvent {
                window_id, event, ..
            } if setup.as_ref().is_some_and(|d| d.window.id() == window_id) => {
                if matches!(&event, WindowEvent::CloseRequested) {
                    if mqtt_dialog.as_ref().is_some_and(Dialog::is_saving) {
                        return;
                    }
                    recorder.take();
                    ha_dialog.take();
                    mqtt_dialog.take();
                    commands_dialog.take();
                    recording_target.take();
                    setup.take();
                    return;
                }
                let subview_open = recorder.is_some()
                    || ha_dialog.is_some()
                    || mqtt_dialog.is_some()
                    || commands_dialog.is_some();
                if let WindowEvent::Focused(focused) = event {
                    let dialog = setup.as_mut().expect("matching setup dialog");
                    dialog.on_focus_changed(focused);
                    if focused {
                        dialog.view.login = login_row(
                            #[cfg(target_os = "linux")]
                            desktop,
                        );
                        #[cfg(windows)]
                        {
                            dialog.view.notification = notification_state(notifications.as_ref());
                        }
                        #[cfg(target_os = "macos")]
                        {
                            let _ = setup_proxy.send_event(UiEvent::CheckNotifications);
                            let proxy = setup_proxy.clone();
                            let config_path = path.clone();
                            thread::spawn(move || {
                                let media = macos_setup::media_permission_granted();
                                if media == Some(true) {
                                    macos_setup::record_device_control_granted(&config_path);
                                }
                                let automation = macos_setup::automation_permission_granted();
                                let _ = proxy
                                    .send_event(UiEvent::Permissions(window_id, media, automation));
                            });
                        }
                        if !subview_open {
                            dialog.window.request_redraw();
                        }
                    }
                } else if subview_open
                    && let WindowEvent::ThemeChanged(theme) = event
                {
                    setup
                        .as_mut()
                        .expect("matching setup dialog")
                        .on_theme_changed(theme);
                }
                if let Some(r) = recorder.as_mut() {
                    let choice = r.input(event);
                    match choice {
                        Some(Choice::Cancel) => {
                            recorder.take();
                            let setup_dlg = setup.as_mut().expect("matching setup dialog");
                            if matches!(recording_target.take(), Some(RecordingTarget::Ha(..))) {
                                if let Some(dialog) = &mut ha_dialog {
                                    dialog.activate_window(setup_dlg.is_focused());
                                } else {
                                    setup_dlg.restore_window();
                                }
                            } else {
                                setup_dlg.restore_window();
                            }
                        }
                        Some(Choice::Paste) => r.paste(),
                        Some(Choice::Save) => {
                            if let Some(chord) = r.candidate.clone() {
                                let result = match &recording_target {
                                    Some(RecordingTarget::Ha(index, binding)) => {
                                        match &mut ha_bindings {
                                            Some(bindings) => apply_ha(
                                                &mut shortcut,
                                                &path,
                                                bindings,
                                                *index,
                                                Some(HaBinding {
                                                    chord: chord.clone(),
                                                    ..binding.clone()
                                                }),
                                            ),
                                            None => Err(anyhow::anyhow!(
                                                "Saved Home Assistant shortcuts are unavailable"
                                            )),
                                        }
                                    }
                                    Some(RecordingTarget::Plugin(pid, hotkey_id)) => {
                                        match shortcut.as_mut() {
                                            Some(h) => h.set_plugin_hotkey(pid, hotkey_id, &chord),
                                            None => Err(anyhow::anyhow!("Shortcuts unavailable")),
                                        }
                                    }
                                    None => Err(anyhow::anyhow!("No shortcut recording active")),
                                };
                                match result {
                                    Ok(()) => {
                                        recorder.take();
                                        let setup_dlg =
                                            setup.as_mut().expect("matching setup dialog");
                                        match recording_target.take() {
                                            Some(RecordingTarget::Ha(..)) => {
                                                if let Some(bindings) = &ha_bindings {
                                                    setup_dlg.view.set_ha_bindings(bindings.clone());
                                                }
                                                let close_ha = ha_dialog
                                                    .as_ref()
                                                    .is_some_and(ha_dialog::Dialog::is_direct_picker);
                                                if close_ha {
                                                    ha_dialog.take();
                                                }
                                                if let (Some(dialog), Some(bindings)) =
                                                    (&mut ha_dialog, &ha_bindings)
                                                {
                                                    dialog.refresh_bindings(bindings);
                                                    dialog.activate_window(setup_dlg.is_focused());
                                                } else {
                                                    setup_dlg.feedback("Shortcut saved.");
                                                    setup_dlg.restore_window();
                                                }
                                            }
                                            Some(RecordingTarget::Plugin(pid, hotkey_id)) => {
                                                let _ = plugin_manager.send(
                                                    &pid,
                                                    &HostMessage::HotkeyRecorded {
                                                        id: hotkey_id,
                                                        chord,
                                                    },
                                                );
                                                setup_dlg.feedback("Shortcut saved.");
                                                setup_dlg.restore_window();
                                            }
                                            None => {
                                                setup_dlg.restore_window();
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        r.set_message(&shortcut_problem(&e));
                                        log(&path, &format!("Shortcut change failed: {e:#}"));
                                    }
                                }
                            }
                        }
                        None => {}
                    }
                    return;
                }
                if let Some(dialog) = ha_dialog.as_mut() {
                    match dialog.input(event) {
                        Some(HaChoice::Close) => {
                            ha_dialog.take();
                            if let Some(setup_dlg) = &mut setup {
                                setup_dlg.restore_window();
                            }
                        }
                        Some(HaChoice::Test(request, settings)) => {
                            test_ha_connection(ha_proxy.clone(), window_id, request, settings);
                        }
                        Some(HaChoice::Save(settings, _page)) => match settings.save(&path) {
                            Ok(()) => {
                                let connection_changed = ha_settings.url != settings.url
                                    || ha_settings.token != settings.token;
                                if connection_changed {
                                    ha_generation.fetch_add(1, Ordering::Relaxed);
                                    ha_check = settings.configured().then_some(true);
                                }
                                ha_settings = Arc::new(settings.clone());
                                if connection_changed {
                                    let msg = HostMessage::HaConfig {
                                        url: ha_settings.url.clone(),
                                        token: ha_settings.token.clone(),
                                    };
                                    for pid in plugin_manager.running_ids_with_capability("ha_api") {
                                        let _ = plugin_manager.send(&pid, &msg);
                                    }
                                }
                                if let Some(setup_dlg) = &mut setup {
                                    setup_dlg.view.ha_configured = settings.configured();
                                    setup_dlg.view.ha_check = ha_check;
                                }
                                let applied =
                                    tx.send(Message::ReconfigureHa(settings.clone())).is_ok();
                                if let Some(setup_dlg) = &mut setup
                                    && applied
                                    && connection_changed
                                    && setup_dlg.return_after_ha_connection()
                                {
                                    ha_dialog.take();
                                    setup_dlg.feedback(if settings.configured() {
                                        "Home Assistant connection verified and saved."
                                    } else {
                                        "Home Assistant disconnected."
                                    });
                                    setup_dlg.restore_window();
                                    return;
                                }
                                dialog.saved(settings);
                                if !applied {
                                    dialog.message(
                                        "Saved. Restart HexaAgent to apply Home Assistant settings.",
                                    );
                                }
                            }
                            Err(error) => dialog.error(error.to_string()),
                        },
                        Some(HaChoice::Record { index, binding }) => {
                            let setup_dlg = setup.as_ref().expect("matching setup dialog");
                            let editor = Recorder::new(
                                setup_dlg.window.clone(),
                                &binding.chord,
                                "Record Home Assistant shortcut",
                                theme_mode,
                                setup_dlg.is_focused(),
                            );
                            recording_target = Some(RecordingTarget::Ha(index, binding));
                            recorder = Some(editor);
                        }
                        Some(HaChoice::Update { index, binding }) => {
                            if let Some(bindings) = &mut ha_bindings {
                                match apply_ha(
                                    &mut shortcut,
                                    &path,
                                    bindings,
                                    Some(index),
                                    Some(binding),
                                ) {
                                    Ok(()) => {
                                        if let Some(setup_dlg) = &mut setup {
                                            setup_dlg.view.set_ha_bindings(bindings.clone());
                                        }
                                        if dialog.is_direct_picker() {
                                            ha_dialog.take();
                                            if let Some(setup_dlg) = &mut setup {
                                                setup_dlg.feedback("Shortcut action updated.");
                                                setup_dlg.restore_window();
                                            }
                                        } else {
                                            dialog.refresh_bindings(bindings);
                                        }
                                    }
                                    Err(error) => {
                                        dialog.error(shortcut_problem(&error));
                                        log(
                                            &path,
                                            &format!("Shortcut action change failed: {error:#}"),
                                        );
                                    }
                                }
                            }
                        }
                        Some(HaChoice::Remove(index)) => {
                            if let Some(bindings) = &mut ha_bindings {
                                match apply_ha(&mut shortcut, &path, bindings, Some(index), None) {
                                    Ok(()) => {
                                        if let Some(setup_dlg) = &mut setup {
                                            setup_dlg.view.set_ha_bindings(bindings.clone());
                                        }
                                        dialog.refresh_bindings(bindings);
                                    }
                                    Err(error) => dialog.message(shortcut_problem(&error)),
                                }
                            }
                        }
                        None => {}
                    }
                    return;
                }
                if let Some(d) = mqtt_dialog.as_mut() {
                    let choice = d.input(event);
                    match choice {
                        Some(MqttChoice::Cancel) => {
                            mqtt_dialog.take();
                            if let Some(setup_dlg) = &mut setup {
                                setup_dlg.restore_window();
                            }
                        }
                        Some(MqttChoice::Save) => match d.config() {
                            Err(e) => d.message(&e.to_string()),
                            Ok(cfg) => {
                                d.set_saving(true);
                                let proxy = mqtt_proxy.clone();
                                let config_path = path.clone();
                                let permissions = d.new_power_permissions();
                                let entities = d.is_entity_picker();
                                #[cfg(target_os = "macos")]
                                let check_media = d.newly_enabled_media_keys();
                                if thread::Builder::new()
                                    .name("mqtt-settings".into())
                                    .spawn(move || {
                                        let result = (|| {
                                            if entities {
                                                cfg.save(&config_path)?;
                                                #[cfg(target_os = "macos")]
                                                let pending = check_media
                                                    .then(macos_setup::missing_media_permission)
                                                    .flatten()
                                                    .map(PendingPermission::Media);
                                                #[cfg(not(target_os = "macos"))]
                                                let pending = None;
                                                return Ok((cfg, pending, None));
                                            }
                                            let lock_permission = if permissions.any() {
                                                power_permissions::request(permissions)?
                                                    .map(PendingPermission::Lock)
                                            } else {
                                                None
                                            };
                                            let ha_warning = home_assistant::wake_registration::save(
                                                &config_path,
                                                &cfg,
                                            )?;
                                            Ok::<_, anyhow::Error>((
                                                cfg,
                                                lock_permission,
                                                ha_warning,
                                            ))
                                        })()
                                        .map_err(|error| format!("{error:#}"));
                                        let _ =
                                            proxy.send_event(UiEvent::MqttSave(window_id, result));
                                    })
                                    .is_err()
                                {
                                    d.set_saving(false);
                                    d.message("Could not start saving settings.");
                                }
                            }
                        },
                        None => {}
                    }
                    return;
                }
                if let Some(d) = commands_dialog.as_mut() {
                    match d.input(event) {
                        Some(CommandsChoice::Close) => {
                            commands_dialog.take();
                            if let Some(setup_dlg) = &mut setup {
                                setup_dlg.restore_window();
                            }
                        }
                        Some(CommandsChoice::Test(request, cmd)) => {
                            let proxy = mqtt_proxy.clone();
                            let name = cmd.name.clone();
                            let fallback_name = name.clone();
                            if thread::Builder::new()
                                .name("custom-command-test".into())
                                .spawn(move || {
                                    let result = agent::run_custom_command(&cmd)
                                        .map_err(|error| format!("{error:#}"));
                                    let _ = proxy.send_event(UiEvent::CommandTest(
                                        window_id, request, name, result,
                                    ));
                                })
                                .is_err()
                            {
                                d.finish_test(
                                    request,
                                    &fallback_name,
                                    Err("Could not start test worker.".into()),
                                );
                            }
                        }
                        Some(CommandsChoice::Save { cfg, summary }) => {
                            let proxy = mqtt_proxy.clone();
                            let config_path = path.clone();
                            if thread::Builder::new()
                                .name("custom-commands-save".into())
                                .spawn(move || {
                                    let result = cfg
                                        .save(&config_path)
                                        .map(|()| (cfg, summary))
                                        .map_err(|error| format!("{error:#}"));
                                    let _ =
                                        proxy.send_event(UiEvent::CommandsSave(window_id, result));
                                })
                                .is_err()
                            {
                                d.save_failed("Could not start saving custom commands.".into());
                            }
                        }
                        None => {}
                    }
                    return;
                }
                let dialog = setup.as_mut().expect("matching setup dialog");
                let Some(action) = dialog.input(event) else {
                    return;
                };
                if action == SetupAction::Close {
                    setup.take();
                    return;
                }
                if action == SetupAction::FinishSetup {
                    match crate::atomic_file::replace(&setup_seen, b"complete\n") {
                        Ok(()) => { setup.take(); }
                        Err(error) => {
                            dialog.feedback("Could not finish setup. Check agent.log and try again.");
                            log(&path, &format!("Could not save first-launch setup status: {error:#}"));
                        }
                    }
                    return;
                }
                dialog.feedback("");
                let result: Result<()> = (|| {
                    match action {
                        SetupAction::Close
                        | SetupAction::FinishSetup
                        | SetupAction::Navigate(_)
                        | SetupAction::CommandsPage(_)
                        | SetupAction::ShortcutsPage(_) => unreachable!(),
                        SetupAction::OpenLog => {
                            crate::logging::open_log(&path)?;
                        }
                        SetupAction::SetDarkMode(dark) => {
                            let next = if dark {
                                ThemeMode::Dark
                            } else {
                                ThemeMode::Light
                            };
                            save_theme_mode(&path, next)?;
                            theme_mode = next;
                            dialog.set_theme_mode(next);
                        }
                        SetupAction::SetWidgetsEnabled(enabled) => {
                            let mut cfg = Config::load(&path)?;
                            cfg.widgets_enabled = enabled;
                            cfg.save(&path)?;
                            exposure_settings.widgets_enabled = enabled;
                            dialog.set_widgets_enabled(enabled);
                            let _ = tx.send(Message::SetWidgetsEnabled(enabled));
                            dialog.feedback(if enabled {
                                "Native widgets enabled."
                            } else {
                                "Native widgets turned off and resources released."
                            });
                        }
                        #[cfg(windows)]
                        SetupAction::InstallPlatformWidget => {
                            match crate::widgets::windows::register_sparse_package() {
                                Ok(msg) => dialog.feedback(msg),
                                Err(error) => dialog.feedback(format!("{error:#}")),
                            }
                        }
                        #[cfg(windows)]
                        SetupAction::RemovePlatformWidget => {
                            match crate::widgets::windows::unregister_sparse_package() {
                                Ok(msg) => dialog.feedback(msg),
                                Err(error) => dialog.feedback(format!("{error:#}")),
                            }
                        }
                        #[cfg(target_os = "linux")]
                        SetupAction::InstallPlatformWidget => {
                            match crate::widgets::linux::install_native_widget() {
                                Ok(msg) => dialog.feedback(msg),
                                Err(error) => dialog.feedback(format!("{error:#}")),
                            }
                        }
                        SetupAction::SetHostFeatures(enabled)
                        | SetupAction::ChooseSetupMode(enabled) => {
                            let mut cfg = Config::load(&path)?;
                            cfg.host_features = enabled;
                            if enabled {
                                cfg.load_secrets();
                            }
                            cfg.save(&path)?;
                            exposure_settings = exposure(&cfg);
                            exposure_settings.apply_to(&mut dialog.view);
                            dialog.set_host_features(enabled);
                            let stopped_plugins = plugin_manager.set_ha_features(enabled);
                            for pid in &stopped_plugins {
                                let _ = tx.send(Message::PluginHaRemove(pid.clone()));
                                if let Some(h) = shortcut.as_mut() {
                                    h.clear_plugin_hotkeys(pid);
                                }
                            }
                            sync_plugin_ha_lifecycle(&plugin_manager, &tx);
                            let snaps = plugin_manager.snapshots();
                            dialog.view.plugins = snaps.clone();
                            if !enabled {
                                ha_dialog.take();
                            }
                            if let Some(tray) = &indicator {
                                let effective_tray = tray_visibility.for_host_features(enabled);
                                let _ = tray.set_visibility(&effective_tray);
                                let _ = tray.sync_plugin_tray(&snaps, &effective_tray);
                            }
                            tx.send(Message::Reconfigure(cfg))
                                .map_err(|_| anyhow::anyhow!("Agent worker stopped"))?;
                            if matches!(action, SetupAction::ChooseSetupMode(_)) {
                                let next_page = if enabled {
                                    SetupPage::SetupConnections
                                } else {
                                    SetupPage::SetupPlugins
                                };
                                dialog.navigate(next_page);
                                if next_page == SetupPage::SetupPlugins
                                    && dialog.view.plugin_catalog.is_none()
                                {
                                    let proxy = setup_proxy.clone();
                                    let _ = thread::Builder::new()
                                        .name("plugin-catalog".into())
                                        .spawn(move || {
                                            let res = plugin_catalog::fetch_catalog()
                                                .map_err(|e| format!("{e:#}"));
                                            let _ =
                                                proxy.send_event(UiEvent::PluginCatalogLoaded(res));
                                        });
                                }
                            } else {
                                dialog.feedback(if enabled {
                                    "HA features enabled."
                                } else {
                                    "HA features disabled (plugins-only mode)."
                                });
                            }
                        }
                        SetupAction::ApplyPreset(preset) => {
                            let mut cfg = Config::load(&path)?;
                            #[cfg(target_os = "macos")]
                            let previous = cfg.clone();
                            cfg.apply_preset(preset);
                            cfg.save(&path)?;
                            #[cfg(target_os = "macos")]
                            if cfg.exposes(crate::mqtt_config::Entity::Network) {
                                agent::request_macos_location_if_needed();
                            }
                            #[cfg(target_os = "macos")]
                            let newly_exposed_media = cfg.newly_exposed_media_keys(&previous);
                            exposure_settings = exposure(&cfg);
                            exposure_settings.apply_to(&mut dialog.view);
                            tx.send(Message::Reconfigure(cfg))
                                .context("Agent worker stopped")?;
                            #[allow(unused_mut)]
                            let mut feedback = format!("Applied {} preset.", preset.title());
                            #[cfg(target_os = "macos")]
                            if newly_exposed_media
                                && let Some(permission) = macos_setup::missing_media_permission()
                            {
                                feedback = format!(
                                    "Enable HexaAgent in {permission} for media keys."
                                );
                                if let Err(error) = macos_setup::open_media_permissions() {
                                    log(
                                        &path,
                                        &format!("Could not open media key permissions: {error:#}"),
                                    );
                                }
                            }
                            dialog.feedback(feedback);
                        }
                        SetupAction::AddHaShortcut | SetupAction::EditHaShortcutTarget(_) => {
                            let edit_action = match action {
                                SetupAction::EditHaShortcutTarget(index) => Some(index),
                                _ => None,
                            };
                            let mut editor = ha_dialog::Dialog::new_shortcut_picker(
                                dialog.window.clone(),
                                (*ha_settings).clone(),
                                ha_bindings.clone().unwrap_or_default(),
                                shortcut.is_some() && ha_bindings.is_some(),
                                edit_action,
                                theme_mode,
                                dialog.is_focused(),
                            );
                            if let Some(HaChoice::Test(request, settings)) = editor.begin_test() {
                                test_ha_connection(
                                    ha_proxy.clone(),
                                    editor.window.id(),
                                    request,
                                    settings,
                                );
                            }
                            ha_dialog = Some(editor);
                        }
                        SetupAction::EditHaShortcutKeys(index) => {
                            let binding = ha_bindings
                                .as_ref()
                                .and_then(|bindings| bindings.get(index))
                                .cloned()
                                .context("Shortcut is unavailable")?;
                            let editor = Recorder::new(
                                dialog.window.clone(),
                                &binding.chord,
                                "Record Home Assistant shortcut",
                                theme_mode,
                                dialog.is_focused(),
                            );
                            recording_target = Some(RecordingTarget::Ha(Some(index), binding));
                            recorder = Some(editor);
                        }
                        SetupAction::SetHaShortcutNotify(index, notify) => {
                            let bindings = ha_bindings
                                .as_mut()
                                .context("Saved Home Assistant shortcuts are unavailable")?;
                            let mut updated = bindings
                                .get(index)
                                .cloned()
                                .context("Shortcut is unavailable")?;
                            updated.notify = notify;
                            apply_ha(
                                &mut shortcut,
                                &path,
                                bindings,
                                Some(index),
                                Some(updated),
                            )?;
                            dialog.view.set_ha_bindings(bindings.clone());
                        }
                        SetupAction::RemoveHaShortcut(index) => {
                            let bindings = ha_bindings
                                .as_mut()
                                .context("Saved Home Assistant shortcuts are unavailable")?;
                            let chord = bindings
                                .get(index)
                                .map(|b| b.chord.clone())
                                .context("Shortcut is unavailable")?;
                            apply_ha(&mut shortcut, &path, bindings, Some(index), None)?;
                            dialog.view.set_ha_bindings(bindings.clone());
                            dialog.feedback(format!("Removed '{chord}'."));
                        }
                        SetupAction::SetLogin(enabled) => {
                            #[cfg(target_os = "macos")]
                            let result = macos_setup::set_login(enabled);
                            #[cfg(any(windows, target_os = "linux"))]
                            let result = login_startup::set(enabled, &path);
                            dialog.view.login = login_row(
                                #[cfg(target_os = "linux")]
                                desktop,
                            );
                            result.context("Could not change login startup")?;
                        }
                        #[cfg(any(windows, target_os = "macos"))]
                        SetupAction::LoginSettings => {
                            #[cfg(target_os = "macos")]
                            macos_setup::open_login_items()?;
                            #[cfg(windows)]
                            login_startup::open_settings()?;
                        }
                        SetupAction::SetNotifications(enabled) => {
                            let mut updated = notification_prefs;
                            updated.enabled = enabled;
                            updated
                                .save(&path)
                                .context("Could not save notification preferences")?;
                            notification_prefs = updated;
                            dialog.view.set_notification_prefs(updated);
                            #[cfg(target_os = "macos")]
                            if enabled && dialog.view.notification == NotificationState::Ask
                                && let Some(center) = &notifications {
                                    dialog.view.notification = NotificationState::Checking;
                                    let proxy = setup_proxy.clone();
                                    center.request_permission(move || {
                                        let _ = proxy.send_event(UiEvent::CheckNotifications);
                                    });
                                }
                        }
                        SetupAction::SetNotificationCategory(category, enabled) => {
                            let mut updated = notification_prefs;
                            updated.set(category, enabled);
                            updated
                                .save(&path)
                                .context("Could not save notification preferences")?;
                            notification_prefs = updated;
                            dialog.view.set_notification_prefs(updated);
                        }
                        SetupAction::SetNotificationSound(enabled) => {
                            let mut updated = notification_prefs;
                            updated.alert_sound = enabled;
                            updated
                                .save(&path)
                                .context("Could not save notification preferences")?;
                            notification_prefs = updated;
                            dialog.view.set_notification_prefs(updated);
                        }
                        #[cfg(any(windows, target_os = "macos"))]
                        SetupAction::NotificationSettings => {
                            #[cfg(target_os = "macos")]
                            macos_setup::open_notification_settings()?;
                            #[cfg(windows)]
                            Notifications::open_settings()?;
                        }
                        #[cfg(windows)]
                        SetupAction::TaskbarSettings => Notifications::open_taskbar_settings()?,
                        SetupAction::TestNotification => {
                            notifications
                                .as_ref()
                                .context("Notification service unavailable")?
                                .show_local(&LocalNotification::test(&status))?;
                            dialog.feedback("Check your desktop or notification center.");
                        }
                        SetupAction::ShowTrayItem(item, shown) => {
                            let mut updated = tray_visibility.clone();
                            updated.set(item, shown);
                            updated.save(&path)?;
                            tray_visibility = updated.clone();
                            dialog.view.tray = updated.clone();
                            if let Some(tray) = &indicator {
                                let effective_tray =
                                    updated.for_host_features(exposure_settings.host_features);
                                tray.set_visibility(&effective_tray)?;
                                if received_status && !failed {
                                    tray.update(&status, Some(&status), &effective_tray)?;
                                }
                            }
                        }
                        SetupAction::EditHa => {
                            let mut editor = ha_dialog::Dialog::new(
                                dialog.window.clone(),
                                (*ha_settings).clone(),
                                ha_bindings.clone().unwrap_or_default(),
                                shortcut.is_some() && ha_bindings.is_some(),
                                ha_dialog::Page::Connection,
                                theme_mode,
                                dialog.is_focused(),
                            );
                            if let Some(HaChoice::Test(request, settings)) = editor.begin_test() {
                                test_ha_connection(ha_proxy.clone(), editor.window.id(), request, settings);
                            }
                            ha_dialog = Some(editor);
                        }
                        SetupAction::EditMqtt | SetupAction::EditPower | SetupAction::EditExposure(_) => {
                            let editor = Dialog::new(
                                dialog.window.clone(),
                                Config::load(&path)?,
                                match action {
                                    SetupAction::EditExposure(group) => mqtt_dialog::Page::Entities(group),
                                    SetupAction::EditPower => mqtt_dialog::Page::Power,
                                    _ => mqtt_dialog::Page::Broker,
                                },
                                theme_mode,
                                dialog.is_focused(),
                            );
                            if editor.needs_wake_mac() {
                                let window = editor.window.id();
                                let proxy = mqtt_proxy.clone();
                                let _ = thread::Builder::new().name("wake-adapter".into()).spawn(move || {
                                    if let Some(mac) = wake_adapter::detected_mac_list() {
                                        let _ = proxy.send_event(UiEvent::WakeMac(window, mac));
                                    }
                                });
                            }
                            mqtt_dialog = Some(editor);
                        }
                        SetupAction::AddCommand | SetupAction::EditCommand(_) => {
                            let edit_index = match action {
                                SetupAction::EditCommand(index) => Some(index),
                                _ => None,
                            };
                            let editor = commands_dialog::Dialog::new_edit(
                                dialog.window.clone(),
                                Config::load(&path)?,
                                edit_index,
                                theme_mode,
                                dialog.is_focused(),
                            );
                            commands_dialog = Some(editor);
                        }
                        SetupAction::TestCommand(index) => {
                            let cmd = dialog
                                .view
                                .commands
                                .get(index)
                                .cloned()
                                .context("Command is unavailable")?;
                            setup_cmd_test_request = setup_cmd_test_request.wrapping_add(1);
                            let request = setup_cmd_test_request;
                            let name = cmd.name.clone();
                            let proxy = mqtt_proxy.clone();
                            dialog.view.testing_command = Some(index);
                            dialog.feedback(format!("Testing '{name}'..."));
                            if thread::Builder::new()
                                .name("custom-command-test".into())
                                .spawn(move || {
                                    let result = agent::run_custom_command(&cmd)
                                        .map_err(|error| format!("{error:#}"));
                                    let _ = proxy.send_event(UiEvent::CommandTest(
                                        window_id, request, name, result,
                                    ));
                                })
                                .is_err()
                            {
                                dialog.view.testing_command = None;
                                dialog.feedback("Could not start command test.");
                            }
                        }
                        SetupAction::SetCommandExposed(index, exposed) => {
                            let mut cfg = Config::load(&path)?;
                            let cmd = cfg
                                .custom_commands
                                .get_mut(index)
                                .context("Command is unavailable")?;
                            cmd.enabled = exposed;
                            let name = cmd.name.clone();
                            cfg.save(&path)?;
                            exposure_settings = exposure(&cfg);
                            exposure_settings.apply_to(&mut dialog.view);
                            tx.send(Message::Reconfigure(cfg))
                                .context("Agent worker stopped")?;
                            dialog.feedback(if exposed {
                                format!("Exposed '{name}' to Home Assistant.")
                            } else {
                                format!("Hidden '{name}' from Home Assistant.")
                            });
                        }
                        SetupAction::RemoveCommand(index) => {
                            let mut cfg = Config::load(&path)?;
                            anyhow::ensure!(
                                index < cfg.custom_commands.len(),
                                "Command is unavailable"
                            );
                            let removed = cfg.custom_commands.remove(index);
                            cfg.save(&path)?;
                            exposure_settings = exposure(&cfg);
                            exposure_settings.apply_to(&mut dialog.view);
                            tx.send(Message::Reconfigure(cfg))
                                .context("Agent worker stopped")?;
                            dialog.feedback(format!("Removed '{}'.", removed.name));
                        }
                        SetupAction::RetryMqtt => {
                            let cfg = Config::load(&path)?;
                            tx.send(Message::Reconfigure(cfg))
                                .context("MQTT worker stopped")?;
                            dialog.view.status = Some(Status {
                                mqtt: MqttStatus::Connecting,
                                ..status.clone()
                            });
                        }
                        #[cfg(target_os = "macos")]
                        SetupAction::LocalNetworkSettings => {
                            macos_setup::open_local_network_settings()?
                        }
                        #[cfg(target_os = "macos")]
                        SetupAction::MediaPermissionSettings => macos_setup::open_media_permissions()?,
                        #[cfg(target_os = "macos")]
                        SetupAction::AutomationSettings => macos_setup::open_automation_permissions()?,
                        SetupAction::SetPluginEnabled(index, enabled) => {
                            if let Some(stopped_id) = plugin_manager.set_enabled(index, enabled)? {
                                if let Some(h) = shortcut.as_mut() {
                                    h.clear_plugin_hotkeys(&stopped_id);
                                }
                                let _ = tx.send(Message::PluginHaRemove(stopped_id));
                            }
                            sync_plugin_ha_lifecycle(&plugin_manager, &tx);
                            sync_share_menu_state(
                                &mut share_menu_synced,
                                &plugin_manager,
                                &path,
                                #[cfg(target_os = "linux")]
                                desktop,
                            );
                            let snaps = plugin_manager.snapshots();
                            if let Some(tray) = &indicator {
                                let _ = tray.sync_plugin_tray(&snaps, &tray_visibility);
                            }
                            dialog.update_plugins(snaps, true);
                        }
                        SetupAction::RestartPlugin(index) => {
                            if let Some(pid) = plugin_manager.plugin_id_at(index) {
                                if let Some(h) = shortcut.as_mut() {
                                    h.clear_plugin_hotkeys(&pid);
                                }
                                let _ = tx.send(Message::PluginHaRemove(pid));
                            }
                            plugin_manager.restart(index);
                            let snaps = plugin_manager.snapshots();
                            if let Some(tray) = &indicator {
                                let _ = tray.sync_plugin_tray(&snaps, &tray_visibility);
                            }
                            dialog.update_plugins(snaps, true);
                        }
                        SetupAction::UninstallPlugin(index) => {
                            let removed_id = plugin_manager.uninstall(index)?;
                            if let Some(h) = shortcut.as_mut() {
                                h.clear_plugin_hotkeys(&removed_id);
                            }
                            let _ = tx.send(Message::PluginHaRemove(removed_id.clone()));
                            sync_plugin_ha_lifecycle(&plugin_manager, &tx);
                            sync_share_menu_state(
                                &mut share_menu_synced,
                                &plugin_manager,
                                &path,
                                #[cfg(target_os = "linux")]
                                desktop,
                            );
                            let snaps = plugin_manager.snapshots();
                            if let Some(tray) = &indicator {
                                let _ = tray.sync_plugin_tray(&snaps, &tray_visibility);
                            }
                            dialog.update_plugins(snaps, true);
                            dialog.feedback(format!("Uninstalled '{removed_id}'."));
                        }
                        SetupAction::InstallCatalogPlugin(cat_index) => {
                            let entry = dialog
                                .view
                                .plugin_catalog
                                .as_ref()
                                .and_then(|res| res.as_ref().ok())
                                .and_then(|list| list.get(cat_index))
                                .cloned()
                                .context("Plugin catalog entry unavailable")?;
                            // Stop existing plugin cleanly if this is an update.
                            plugin_manager.stop_by_id(&entry.id);
                            let _ = tx.send(Message::PluginHaRemove(entry.id.clone()));
                            let pid = entry.id.clone();
                            let dir = plugin_manager.plugins_dir().to_path_buf();
                            let proxy = setup_proxy.clone();
                            dialog.view.installing_plugin = Some(pid.clone());
                            dialog.feedback(format!("Installing '{}' (verifying SHA-256)...", entry.name));
                            if thread::Builder::new()
                                .name("plugin-install".into())
                                .spawn(move || {
                                    let res = plugin_catalog::install_plugin(&dir, &entry)
                                        .map_err(|e| format!("{e:#}"));
                                    let _ = proxy.send_event(UiEvent::PluginInstalled(pid, res));
                                })
                                .is_err()
                            {
                                dialog.view.installing_plugin = None;
                                dialog.feedback("Could not start plugin installer thread.");
                            }
                        }
                        SetupAction::RefreshPluginCatalog => {
                            let proxy = setup_proxy.clone();
                            let _ = thread::Builder::new()
                                .name("plugin-catalog".into())
                                .spawn(move || {
                                    let res = plugin_catalog::fetch_catalog()
                                        .map_err(|e| format!("{e:#}"));
                                    let _ = proxy.send_event(UiEvent::PluginCatalogLoaded(res));
                                });
                        }
                        SetupAction::RescanPlugins => {
                            for removed_id in plugin_manager.rescan(true) {
                                if let Some(h) = shortcut.as_mut() {
                                    h.clear_plugin_hotkeys(&removed_id);
                                }
                                let _ = tx.send(Message::PluginHaRemove(removed_id));
                            }
                            sync_plugin_ha_lifecycle(&plugin_manager, &tx);
                            sync_share_menu_state(
                                &mut share_menu_synced,
                                &plugin_manager,
                                &path,
                                #[cfg(target_os = "linux")]
                                desktop,
                            );
                            let snaps = plugin_manager.snapshots();
                            if let Some(tray) = &indicator {
                                let _ = tray.sync_plugin_tray(&snaps, &tray_visibility);
                            }
                            let count = snaps.len();
                            dialog.update_plugins(snaps, true);
                            dialog.feedback(format!("Found {count} plugin(s)."));
                        }
                        SetupAction::OpenPluginsFolder => {
                            std::fs::create_dir_all(plugin_manager.plugins_dir())?;
                            crate::logging::open_path(plugin_manager.plugins_dir())?;
                        }
                        SetupAction::PluginUiEvent => {
                            while let Some(ev) = dialog.take_plugin_action() {
                                match ev {
                                    PluginUiAction::Send(pid, msg) => {
                                        plugin_manager.send(&pid, &msg)?;
                                    }
                                    PluginUiAction::PickPath {
                                        plugin_id,
                                        picker_id,
                                        kind,
                                        initial,
                                    } => {
                                        let picker_proxy = setup_proxy.clone();
                                        let init = (!initial.is_empty()).then_some(initial);
                                        file_picker::spawn_picker(kind, init, move |paths| {
                                            let _ = picker_proxy.send_event(
                                                UiEvent::PluginPickedPaths(
                                                    plugin_id, picker_id, paths,
                                                ),
                                            );
                                        });
                                    }
                                    PluginUiAction::CopyText(text) => {
                                        arboard::Clipboard::new()
                                            .and_then(|mut c| c.set_text(text))
                                            .map_err(|e| anyhow::anyhow!("{e}"))?;
                                        dialog.feedback("Copied link to clipboard.");
                                    }
                                    PluginUiAction::OpenUrl(url) => {
                                        agent::open_url(&url)?;
                                    }
                                }
                            }
                        }
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    let message = match action {
                        SetupAction::OpenLog => "Could not open agent.log.",
                        SetupAction::ApplyPreset(_) => {
                            "Could not save entity preset. Open the log for details."
                        }
                        SetupAction::SetLogin(_) => {
                            "Could not change login startup. Open the log for details."
                        }
                        SetupAction::TestNotification => {
                            "Couldn't send a test. Check desktop notifications."
                        }
                        SetupAction::EditHa
                        | SetupAction::AddHaShortcut
                        | SetupAction::EditHaShortcutTarget(_) => "Could not open Home Assistant settings.",
                        SetupAction::EditHaShortcutKeys(_) => "Could not open the shortcut recorder.",
                        SetupAction::SetHaShortcutNotify(..) | SetupAction::RemoveHaShortcut(_) => {
                            "Could not update the shortcut. Open the log for details."
                        }
                        SetupAction::ShowTrayItem(..) => {
                            "Could not apply menu bar settings. Open the log for details."
                        }
                        SetupAction::EditMqtt | SetupAction::EditPower | SetupAction::EditExposure(_) => {
                            "Could not open device settings. Open the log for details."
                        }
                        SetupAction::AddCommand | SetupAction::EditCommand(_) => {
                            "Could not open custom command editor. Open the log for details."
                        }
                        SetupAction::SetCommandExposed(..)
                        | SetupAction::RemoveCommand(_)
                        | SetupAction::TestCommand(_) => {
                            "Could not update custom command. Open the log for details."
                        }
                        SetupAction::SetDarkMode(_) => {
                            "Could not save theme preference. Open the log for details."
                        }
                        SetupAction::RetryMqtt => "Could not retry MQTT. Open the log for details.",
                        _ => "Could not apply this change. Open the log for details.",
                    };
                    if let Some(dialog) = &mut setup {
                        dialog.feedback(message);
                    }
                    log(&path, &format!("Setup action failed: {error:#}"));
                }
            }
            Event::RedrawRequested(id) if setup.as_ref().is_some_and(|d| d.window.id() == id) => {
                let setup_dlg = setup.as_mut().expect("matching setup dialog");
                if let Some(r) = recorder.as_mut() {
                    if let Err(e) = r.draw(setup_dlg.surface_mut()) {
                        log(&path, &format!("Recorder drawing failed: {e:#}"));
                        recorder.take();
                        if matches!(recording_target.take(), Some(RecordingTarget::Ha(..))) {
                            if let Some(dialog) = &mut ha_dialog {
                                dialog.message("Could not display the shortcut recorder.");
                                dialog.activate_window(setup_dlg.is_focused());
                            } else {
                                setup_dlg.feedback("Could not display the shortcut recorder.");
                                setup_dlg.restore_window();
                            }
                        } else {
                            setup_dlg.feedback("Could not display the shortcut recorder.");
                            setup_dlg.restore_window();
                        }
                    }
                } else if let Some(dialog) = ha_dialog.as_mut() {
                    if let Err(error) = dialog.draw(setup_dlg.surface_mut()) {
                        log(
                            &path,
                            &format!("Home Assistant settings drawing failed: {error:#}"),
                        );
                        ha_dialog.take();
                        setup_dlg.feedback("Home Assistant settings could not be displayed.");
                        setup_dlg.restore_window();
                    }
                } else if let Some(d) = mqtt_dialog.as_mut() {
                    if d.draw(setup_dlg.surface_mut()).is_err() {
                        log(&path, "MQTT settings display failed");
                        mqtt_dialog.take();
                        setup_dlg.feedback("MQTT settings could not be displayed.");
                        setup_dlg.restore_window();
                    }
                } else if let Some(d) = commands_dialog.as_mut() {
                    if d.draw(setup_dlg.surface_mut()).is_err() {
                        log(&path, "Custom commands display failed");
                        commands_dialog.take();
                        setup_dlg.feedback("Custom commands could not be displayed.");
                        setup_dlg.restore_window();
                    }
                } else if let Err(error) = setup_dlg.draw() {
                    log(
                        &path,
                        &format!("Could not display HexaAgent settings: {error:#}"),
                    );
                    setup.take();
                }
            }
            Event::UserEvent(UiEvent::WakeMac(window, mac)) => {
                if let Some(dialog) = mqtt_dialog.as_mut().filter(|d| d.window.id() == window) {
                    dialog.detected_wake_mac(mac);
                }
            }
            Event::UserEvent(UiEvent::MqttSave(window, result)) => {
                if let Some(dialog) = mqtt_dialog.as_mut().filter(|d| d.window.id() == window) {
                    dialog.set_saving(false);
                    if let Err(error) = &result {
                        dialog.message(error);
                        let _ = tx.send(Message::RefreshDiscovery);
                    }
                }
                if let Ok((cfg, pending_permission, ha_warning)) = result {
                    #[cfg(target_os = "macos")]
                    if cfg.exposes(crate::mqtt_config::Entity::Network) {
                        agent::request_macos_location_if_needed();
                    }
                    exposure_settings = exposure(&cfg);
                    let mqtt = if cfg.host.is_empty() {
                        MqttStatus::NotConfigured
                    } else {
                        MqttStatus::Connecting
                    };
                    if tx.send(Message::Reconfigure(cfg)).is_ok() {
                        mqtt_dialog.take();
                        if let Some(dialog) = &mut setup {
                            exposure_settings.apply_to(&mut dialog.view);
                            dialog.view.status = Some(Status {
                                mqtt,
                                ..status.clone()
                            });
                            match pending_permission {
                                Some(PendingPermission::Lock(permission)) => {
                                    dialog.feedback(format!("Lock needs {permission} access."));
                                }
                                #[cfg(target_os = "macos")]
                                Some(PendingPermission::Media(permission)) => {
                                    dialog.feedback(format!(
                                        "Enable HexaAgent in {permission} for media keys."
                                    ));
                                }
                                None => {
                                    if let Some(warning) = ha_warning {
                                        dialog.feedback(warning);
                                    }
                                }
                            }
                            dialog.restore_window();
                        }
                        #[cfg(target_os = "macos")]
                        if pending_permission.is_some()
                            && let Err(error) = macos_setup::open_media_permissions()
                        {
                            log(
                                &path,
                                &format!("Could not open device control permissions: {error:#}"),
                            );
                        }
                    } else if let Some(dialog) = &mut mqtt_dialog {
                        dialog.message("Saved. Restart the agent to apply settings.");
                    }
                }
            }
            Event::UserEvent(UiEvent::CommandTest(window, request, name, result)) => {
                if let Some(dialog) = commands_dialog
                    .as_mut()
                    .filter(|d| d.window.id() == window && d.has_test_request(request))
                {
                    dialog.finish_test(request, &name, result);
                } else if request == setup_cmd_test_request
                    && let Some(dialog) = setup.as_mut().filter(|d| d.window.id() == window)
                {
                    dialog.view.testing_command = None;
                    match result {
                        Ok(()) => dialog.feedback(format!("Test succeeded: '{name}'.")),
                        Err(error) => dialog.feedback(format!("Test failed: {error}")),
                    }
                }
            }
            Event::UserEvent(UiEvent::CommandsSave(window, result)) => {
                match result {
                    Ok((cfg, summary)) => {
                        exposure_settings = exposure(&cfg);
                        let mqtt = if cfg.host.is_empty() {
                            MqttStatus::NotConfigured
                        } else {
                            MqttStatus::Connecting
                        };
                        let reconfigured = tx.send(Message::Reconfigure(cfg.clone())).is_ok();
                        let message = if reconfigured {
                            summary
                        } else {
                            "Saved. Restart the agent to apply changes.".into()
                        };
                        if let Some(dialog) = &mut setup {
                            exposure_settings.apply_to(&mut dialog.view);
                            dialog.view.status = Some(Status {
                                mqtt,
                                ..status.clone()
                            });
                        }
                        if commands_dialog
                            .as_ref()
                            .is_some_and(|d| d.window.id() == window && d.is_single_edit())
                        {
                            commands_dialog.take();
                            if let Some(dialog) = &mut setup {
                                dialog.feedback(message);
                                dialog.restore_window();
                            }
                        } else if let Some(dialog) =
                            commands_dialog.as_mut().filter(|d| d.window.id() == window)
                        {
                            dialog.saved(cfg, message);
                        }
                    }
                    Err(error) => {
                        if let Some(dialog) =
                            commands_dialog.as_mut().filter(|d| d.window.id() == window)
                        {
                            dialog.save_failed(error);
                        }
                    }
                }
            }
            Event::UserEvent(UiEvent::Failed(e)) => {
                log(&path, &format!("Agent stopped: {e}"));
                failed = true;
                let had_subview = recorder.take().is_some()
                    | mqtt_dialog.take().is_some()
                    | commands_dialog.take().is_some()
                    | ha_dialog.take().is_some();
                recording_target.take();
                if let Some(t) = &indicator {
                    t.failed();
                }
                if let Some(dialog) = &mut setup {
                    dialog.view.failed = true;
                    if had_subview {
                        dialog.restore_window();
                    }
                    dialog.show();
                }
            }
            Event::UserEvent(UiEvent::Restart(e)) => {
                log(&path, &format!("Agent worker failed: {e}"));
                UiResources {
                    recorder: &mut recorder,
                    mqtt_dialog: &mut mqtt_dialog,
                    commands_dialog: &mut commands_dialog,
                    ha_dialog: &mut ha_dialog,
                    setup: &mut setup,
                    shortcut: &mut shortcut,
                    indicator: &mut indicator,
                    instance_guard: &mut instance_guard,
                    plugin_manager: &mut plugin_manager,
                }
                .teardown();
                *flow = ControlFlow::ExitWithCode(1);
            }
            Event::UserEvent(UiEvent::Focus) => {
                if !focus_active_dialog(&setup) {
                    let snaps = plugin_manager.snapshots();
                    let page = default_settings_page(exposure_settings.host_features, &snaps);
                    let view = setup_view(SetupViewInput {
                        status: received_status.then(|| status.clone()),
                        failed,
                        notification_prefs,
                        notifications: notifications.as_ref(),
                        ha_bindings: ha_bindings.clone().unwrap_or_default(),
                        ha_shortcuts_available: shortcut.is_some() && ha_bindings.is_some(),
                        ha_settings: &ha_settings,
                        ha_feedback: &ha_feedback,
                        exposure: &exposure_settings,
                        ha_check,
                        tray: tray_visibility.clone(),
                        plugins: snaps,
                        #[cfg(target_os = "linux")]
                        desktop,
                    });
                    open_setup_dialog(
                        &mut setup,
                        target,
                        view,
                        page,
                        theme_mode,
                        &path,
                        "settings",
                    );
                }
            }
            #[cfg(unix)]
            Event::UserEvent(UiEvent::Shutdown) => {
                log(&path, "Received termination signal; shutting down cleanly");
                plugin_manager.stop_all();
                if failed || tx.send(Message::Local(Command::Shutdown)).is_err() {
                    UiResources {
                        recorder: &mut recorder,
                        mqtt_dialog: &mut mqtt_dialog,
                        commands_dialog: &mut commands_dialog,
                        ha_dialog: &mut ha_dialog,
                        setup: &mut setup,
                        shortcut: &mut shortcut,
                        indicator: &mut indicator,
                        instance_guard: &mut instance_guard,
                        plugin_manager: &mut plugin_manager,
                    }
                    .teardown();
                    *flow = ControlFlow::Exit;
                } else {
                    quit_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(3));
                }
            }
            Event::UserEvent(UiEvent::UpgradeHandoff) => {
                log(&path, "Handing off cleanly for in-place upgrade");
                plugin_manager.stop_all();
                if failed || tx.send(Message::Local(Command::UpgradeHandoff)).is_err() {
                    UiResources {
                        recorder: &mut recorder,
                        mqtt_dialog: &mut mqtt_dialog,
                        commands_dialog: &mut commands_dialog,
                        ha_dialog: &mut ha_dialog,
                        setup: &mut setup,
                        shortcut: &mut shortcut,
                        indicator: &mut indicator,
                        instance_guard: &mut instance_guard,
                        plugin_manager: &mut plugin_manager,
                    }
                    .teardown();
                    *flow = ControlFlow::Exit;
                } else {
                    quit_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(3));
                }
            }
            #[cfg(target_os = "linux")]
            Event::UserEvent(UiEvent::BinaryReplaced(exe)) => {
                log(
                    &path,
                    &format!(
                        "Detected in-place binary upgrade at {}; restarting cleanly",
                        exe.display()
                    ),
                );
                plugin_manager.stop_all();
                pending_reexec = Some(exe);
                if failed || tx.send(Message::Local(Command::UpgradeHandoff)).is_err() {
                    UiResources {
                        recorder: &mut recorder,
                        mqtt_dialog: &mut mqtt_dialog,
                        commands_dialog: &mut commands_dialog,
                        ha_dialog: &mut ha_dialog,
                        setup: &mut setup,
                        shortcut: &mut shortcut,
                        indicator: &mut indicator,
                        instance_guard: &mut instance_guard,
                        plugin_manager: &mut plugin_manager,
                    }
                    .teardown();
                    if let Some(target_exe) = pending_reexec.take() {
                        spawn_linux_reexec(&target_exe, &path, desktop);
                    }
                    *flow = ControlFlow::Exit;
                } else {
                    quit_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(3));
                }
            }
            Event::UserEvent(UiEvent::Stopped) => {
                UiResources {
                    recorder: &mut recorder,
                    mqtt_dialog: &mut mqtt_dialog,
                    commands_dialog: &mut commands_dialog,
                    ha_dialog: &mut ha_dialog,
                    setup: &mut setup,
                    shortcut: &mut shortcut,
                    indicator: &mut indicator,
                    instance_guard: &mut instance_guard,
                    plugin_manager: &mut plugin_manager,
                }
                .teardown();
                #[cfg(target_os = "linux")]
                if let Some(target_exe) = pending_reexec.take() {
                    spawn_linux_reexec(&target_exe, &path, desktop);
                }
                *flow = ControlFlow::Exit;
            }
            Event::RedrawEventsCleared => {
                let now = Instant::now();
                let caret = if recorder.is_some() {
                    None
                } else if let Some(dialog) = ha_dialog.as_mut() {
                    dialog.caret_deadline(now)
                } else if let Some(dialog) = mqtt_dialog.as_mut() {
                    dialog.caret_deadline(now)
                } else if let Some(dialog) = commands_dialog.as_mut() {
                    dialog.caret_deadline(now)
                } else {
                    None
                };
                let deadline = [quit_deadline, caret].into_iter().flatten().min();
                if let Some(deadline) = deadline {
                    *flow = ControlFlow::WaitUntil(deadline);
                }
            }
            #[cfg(has_ui_probe)]
            Event::UserEvent(UiEvent::UiProbe(req)) => {
                let mut ctx = super::ui_probe::ProbeContext {
                    target,
                    path: &path,
                    setup: &mut setup,
                    plugin_manager: &mut plugin_manager,
                    indicator: &indicator,
                    tray_visibility: &tray_visibility,
                    theme_mode: &mut theme_mode,
                    tx: &tx,
                    setup_proxy: &setup_proxy,
                    plugin_event_seq,
                    build_view: &|plugins| {
                        setup_view(SetupViewInput {
                            status: received_status.then(|| status.clone()),
                            failed,
                            notification_prefs,
                            notifications: notifications.as_ref(),
                            ha_bindings: ha_bindings.clone().unwrap_or_default(),
                            ha_shortcuts_available: shortcut.is_some() && ha_bindings.is_some(),
                            ha_settings: &ha_settings,
                            ha_feedback: &ha_feedback,
                            exposure: &exposure_settings,
                            ha_check,
                            tray: tray_visibility.clone(),
                            plugins,
                            #[cfg(target_os = "linux")]
                            desktop,
                        })
                    },
                };
                super::ui_probe::handle(req, &mut ctx);
            }
            #[cfg(target_os = "macos")]
            Event::Reopen { .. } => {
                focus_active_dialog(&setup);
            }
            _ => {}
        }
        })();
        if !matches!(*flow, ControlFlow::Exit | ControlFlow::ExitWithCode(_))
            && quit_deadline.is_some_and(|deadline| Instant::now() >= deadline)
        {
            log(&path, "Agent shutdown timed out; forcing clean exit");
            UiResources {
                recorder: &mut recorder,
                mqtt_dialog: &mut mqtt_dialog,
                commands_dialog: &mut commands_dialog,
                ha_dialog: &mut ha_dialog,
                setup: &mut setup,
                shortcut: &mut shortcut,
                indicator: &mut indicator,
                instance_guard: &mut instance_guard,
                plugin_manager: &mut plugin_manager,
            }
            .teardown();
            #[cfg(target_os = "linux")]
            if let Some(target_exe) = pending_reexec.take() {
                spawn_linux_reexec(&target_exe, &path, desktop);
            }
            *flow = ControlFlow::Exit;
        }
        if !matches!(*flow, ControlFlow::Exit | ControlFlow::ExitWithCode(_)) {
            let has_dialog = setup.is_some();
            if had_dialog && !has_dialog {
                super::dialog_canvas::clear_system_fonts();
                trim_linux_heap();
            }
            had_dialog = has_dialog;
            #[cfg(target_os = "macos")]
            if has_dialog != dock_visible {
                use tao::platform::macos::{ActivationPolicy, EventLoopWindowTargetExtMacOS};
                target.set_activation_policy_at_runtime(if has_dialog {
                    ActivationPolicy::Regular
                } else {
                    ActivationPolicy::Accessory
                });
                dock_visible = has_dialog;
                if has_dialog {
                    dialog_canvas::apply_macos_app_icon();
                    focus_active_dialog(&setup);
                }
            }
        }
    })
}

fn sync_plugin_ha_lifecycle(plugin_manager: &PluginManager, tx: &mpsc::Sender<Message>) {
    let list = plugin_manager
        .snapshots()
        .into_iter()
        .filter(|s| s.has_capability("ha"))
        .map(|s| (s.id, s.name, s.enabled, s.ha_plugin_switch))
        .collect();
    let _ = tx.send(Message::PluginSyncLifecycle(list));
}
