//! Background helpers, dialog view builders, and persisted desktop UI state.
#[cfg(any(windows, target_os = "linux"))]
use super::super::login_startup;
#[cfg(target_os = "macos")]
use super::super::macos_setup;
use super::{
    super::{
        commands_dialog,
        dialog_canvas::{self, ThemeMode},
        ha_dialog,
        indicator::Indicator,
        mqtt_dialog::{Dialog, Group},
        notifications::{NotificationPreferences, Notifications},
        recorder::Recorder,
        setup_dialog::{
            self, Action as SetupAction, NotificationState, Page as SetupPage, notification_summary,
        },
        shortcut::Shortcut,
    },
    UiEvent,
};
use crate::{
    agent::Status,
    home_assistant::{self, Settings as HaSettings},
    logging::log,
    mqtt_config::{Config, CustomCommand, ExposurePreset},
    shortcut_config::HaBinding,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Instant, SystemTime},
};
use tao::{
    event_loop::{EventLoopProxy, EventLoopWindowTarget},
    window::WindowId,
};

pub(super) struct HaJob {
    pub(super) generation: u64,
    pub(super) deadline: Instant,
    pub(super) wall_deadline: SystemTime,
    pub(super) settings: Arc<HaSettings>,
    pub(super) binding: HaBinding,
}

pub(super) fn run_ha_actions(
    proxy: EventLoopProxy<UiEvent>,
    generation: Arc<AtomicU64>,
) -> mpsc::SyncSender<HaJob> {
    let (tx, rx) = mpsc::sync_channel::<HaJob>(8);
    thread::spawn(move || {
        while let Ok(job) = rx.recv() {
            if generation.load(Ordering::Relaxed) != job.generation {
                continue;
            }
            let message =
                if Instant::now() >= job.deadline || SystemTime::now() >= job.wall_deadline {
                    Some("Home Assistant shortcut expired while busy.".into())
                } else {
                    match home_assistant::execute(
                        &job.settings,
                        &job.binding.entity_id,
                        job.binding.action,
                    ) {
                        Ok(Some(state)) => Some(format!("{state} | {}", job.binding.entity_id)),
                        Ok(None) if job.binding.notify => Some(format!(
                            "{} {}",
                            job.binding.action.completed_label(),
                            job.binding.entity_id
                        )),
                        Ok(None) => None,
                        Err(error) => Some(error.to_string()),
                    }
                };
            if let Some(message) = message {
                let _ = proxy.send_event(UiEvent::HaAction(job.generation, message));
            }
        }
    });
    tx
}

pub(super) fn test_ha_connection(
    proxy: EventLoopProxy<UiEvent>,
    window: WindowId,
    request: u64,
    settings: HaSettings,
) {
    thread::spawn(move || {
        let result = home_assistant::entities(&settings).map_err(|error| error.to_string());
        let _ = proxy.send_event(UiEvent::HaEntities(window, request, result));
    });
}

pub(super) fn login_row(
    #[cfg(target_os = "linux")] desktop: bool,
) -> (&'static str, Option<(&'static str, SetupAction)>) {
    use SetupAction::SetLogin;
    let on = (
        "Starts when you sign in",
        Some(("Turn off", SetLogin(false))),
    );
    let off = (
        "Off. Open HexaAgent when you sign in.",
        Some(("Enable", SetLogin(true))),
    );
    #[cfg(target_os = "macos")]
    let settings = Some(("Open Settings", SetupAction::LoginSettings));

    #[cfg(target_os = "macos")]
    {
        use macos_setup::LoginStartup::*;
        match macos_setup::LoginStartup::read() {
            Enabled => on,
            NotRegistered => off,
            NeedsApproval => (
                "Allow background startup in Login Items",
                Some(("Not granted", SetupAction::LoginSettings)),
            ),
            CopyToApplications => ("Move the app to Applications to enable", None),
            Unknown => ("Check your system login settings", settings),
        }
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        use login_startup::LoginStartup::*;
        #[cfg(target_os = "linux")]
        if !desktop {
            return ("Available from the installed desktop launcher", None);
        }
        match login_startup::read() {
            Ok(Enabled) => on,
            Ok(Disabled) => off,
            #[cfg(target_os = "linux")]
            Ok(External) => ("Managed by your desktop's Startup Apps", None),
            #[cfg(windows)]
            Ok(NeedsApproval) => (
                "Enable the agent in Windows Startup Apps",
                Some(("Not granted", SetupAction::LoginSettings)),
            ),
            Err(_) => ("Could not read login startup", None),
        }
    }
}

pub(super) fn notification_state(center: Option<&Notifications>) -> NotificationState {
    let Some(_center) = center else {
        return NotificationState::Unavailable;
    };
    #[cfg(target_os = "macos")]
    return NotificationState::Checking;
    #[cfg(windows)]
    return match _center.enabled() {
        Ok(true) => NotificationState::Available,
        Ok(false) => NotificationState::SystemOff,
        Err(_) => NotificationState::Unavailable,
    };
    #[cfg(target_os = "linux")]
    NotificationState::Available
}

#[derive(Clone)]
pub(super) struct ExposureState {
    pub(super) groups: [String; Group::ALL.len()],
    pub(super) summary: String,
    pub(super) commands: Vec<CustomCommand>,
    pub(super) preset: Option<ExposurePreset>,
}

impl ExposureState {
    pub(super) fn apply_to(&self, view: &mut setup_dialog::View) {
        view.exposure.clone_from(&self.groups);
        view.exposure_summary.clone_from(&self.summary);
        view.set_commands(self.commands.clone());
        view.preset = self.preset;
    }
}

pub(super) struct SetupViewInput<'a> {
    pub(super) status: Option<Status>,
    pub(super) failed: bool,
    pub(super) notification_prefs: NotificationPreferences,
    pub(super) notifications: Option<&'a Notifications>,
    pub(super) shortcut: setup_dialog::ShortcutRow,
    pub(super) ha_bindings: Vec<HaBinding>,
    pub(super) ha_shortcuts_available: bool,
    pub(super) ha_settings: &'a HaSettings,
    pub(super) ha_feedback: &'a str,
    pub(super) exposure: &'a ExposureState,
    pub(super) ha_check: Option<bool>,
    pub(super) tray: super::super::indicator::Visibility,
    #[cfg(target_os = "linux")]
    pub(super) desktop: bool,
}

pub(super) fn setup_view(input: SetupViewInput<'_>) -> setup_dialog::View {
    setup_dialog::View {
        status: input.status,
        failed: input.failed,
        dark_mode: false,
        login: login_row(
            #[cfg(target_os = "linux")]
            input.desktop,
        ),
        notification: notification_state(input.notifications),
        notification_prefs: input.notification_prefs,
        notification_summary: notification_summary(input.notification_prefs),
        shortcut: input.shortcut,
        ha_bindings: input.ha_bindings,
        ha_shortcuts_available: input.ha_shortcuts_available,
        shortcuts_offset: 0,
        confirm_remove_shortcut: None,
        ha_configured: input.ha_settings.configured(),
        ha_check: input.ha_check,
        door_sensor: input.ha_settings.door.clone(),
        door_enabled: input.ha_settings.enabled == Some(true),
        allow_mic_override: input.ha_settings.allow_mic_override,
        focus_target: input.ha_settings.focus_on_open.clone(),
        restore_focus: input.ha_settings.restore_focus_on_close,
        focus_targets: None,
        exposure: input.exposure.groups.clone(),
        exposure_summary: input.exposure.summary.clone(),
        commands: input.exposure.commands.clone(),
        commands_offset: 0,
        confirm_remove_command: None,
        testing_command: None,
        preset: input.exposure.preset,
        tray: input.tray,
        #[cfg(target_os = "macos")]
        media_permission: None,
        #[cfg(target_os = "macos")]
        automation_permission: None,
        ha_feedback: input.ha_feedback.into(),
    }
}

pub(super) fn exposure(cfg: &Config) -> ExposureState {
    let groups = Group::ALL.map(|group| {
        let total = group.entities().len();
        let selected = group
            .entities()
            .iter()
            .filter(|(entity, _)| cfg.exposes(*entity))
            .count();
        if group == Group::SystemHealth && selected > 0 {
            format!(
                "{selected} of {total} enabled, every {} s",
                cfg.metric_interval_secs
            )
        } else {
            format!("{selected} of {total} enabled")
        }
    });
    let (enabled, total) = cfg.exposed_count();
    ExposureState {
        groups,
        summary: format!("{enabled} of {total} entities enabled"),
        commands: cfg.custom_commands.clone(),
        preset: cfg.matching_preset(),
    }
}

pub(super) fn shortcut_row(
    shortcut: Option<&Shortcut>,
    issue: Option<&str>,
) -> setup_dialog::ShortcutRow {
    let binding = shortcut
        .map(|shortcut| shortcut.binding.as_str())
        .unwrap_or("");
    setup_dialog::ShortcutRow {
        detail: issue
            .unwrap_or(if binding.is_empty() {
                "Disabled"
            } else {
                binding
            })
            .into(),
        editable: shortcut.is_some(),
        enabled: !binding.is_empty(),
    }
}

#[cfg(target_os = "linux")]
pub(super) fn spawn_linux_reexec(exe: &Path, path: &Path, desktop: bool) {
    let mut cmd = std::process::Command::new(exe);
    if desktop {
        cmd.arg("--desktop");
    } else {
        cmd.arg(path);
    }
    cmd.arg("--background");
    if let Err(error) = cmd.spawn() {
        log(
            path,
            &format!(
                "Could not relaunch upgraded binary {}: {error:#}",
                exe.display()
            ),
        );
    }
}

pub(super) fn focus_active_dialog(
    setup: &Option<setup_dialog::Dialog>,
    mqtt_dialog: &Option<Dialog>,
    commands_dialog: &Option<commands_dialog::Dialog>,
    ha_dialog: &Option<ha_dialog::Dialog>,
    recorder: &Option<Recorder>,
) -> bool {
    if let Some(dialog) = mqtt_dialog {
        dialog_canvas::focus_window(&dialog.window);
    } else if let Some(dialog) = commands_dialog {
        dialog.show();
    } else if let Some(dialog) = recorder {
        dialog_canvas::focus_window(&dialog.window);
    } else if let Some(dialog) = ha_dialog {
        dialog.show();
    } else if let Some(dialog) = setup {
        dialog.show();
    } else {
        return false;
    }
    true
}

pub(super) struct UiResources<'a> {
    pub(super) recorder: &'a mut Option<Recorder>,
    pub(super) mqtt_dialog: &'a mut Option<Dialog>,
    pub(super) commands_dialog: &'a mut Option<commands_dialog::Dialog>,
    pub(super) ha_dialog: &'a mut Option<ha_dialog::Dialog>,
    pub(super) setup: &'a mut Option<setup_dialog::Dialog>,
    pub(super) shortcut: &'a mut Option<Shortcut>,
    pub(super) indicator: &'a mut Option<Indicator>,
    pub(super) instance_guard: &'a mut Option<crate::instance::InstanceGuard>,
}

impl UiResources<'_> {
    pub(super) fn teardown(self) {
        self.recorder.take();
        self.mqtt_dialog.take();
        self.commands_dialog.take();
        self.ha_dialog.take();
        self.setup.take();
        self.shortcut.take();
        self.indicator.take();
        self.instance_guard.take();
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct ThemeFile {
    mode: ThemeMode,
}

pub(super) fn load_theme_mode(config_path: &Path) -> Result<ThemeMode> {
    match std::fs::read_to_string(config_path.with_file_name("theme.toml")) {
        Ok(raw) => Ok(toml::from_str::<ThemeFile>(&raw)?.mode),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ThemeMode::System),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn save_theme_mode(config_path: &Path, mode: ThemeMode) -> Result<()> {
    let encoded = toml::to_string(&ThemeFile { mode })?;
    crate::atomic_file::replace(
        &config_path.with_file_name("theme.toml"),
        encoded.as_bytes(),
    )?;
    Ok(())
}

pub(super) fn open_setup_dialog(
    setup: &mut Option<setup_dialog::Dialog>,
    target: &EventLoopWindowTarget<UiEvent>,
    view: setup_dialog::View,
    page: SetupPage,
    theme_mode: ThemeMode,
    path: &Path,
    label: &str,
) {
    match setup_dialog::Dialog::new(target, view, page, theme_mode) {
        Ok(dialog) => *setup = Some(dialog),
        Err(error) => log(
            path,
            &format!("Could not open HexaAgent {label}: {error:#}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn exposure_reflects_presets_and_metric_interval() {
        let mut cfg = Config::default();
        cfg.apply_preset(ExposurePreset::Minimal);
        let min = exposure(&cfg);
        assert_eq!(min.preset, Some(ExposurePreset::Minimal));
        assert!(min.summary.starts_with("1 of "));

        cfg.apply_preset(ExposurePreset::Everything);
        cfg.metric_interval_secs = 15;
        let all = exposure(&cfg);
        assert_eq!(all.preset, Some(ExposurePreset::Everything));
        assert!(all.groups.iter().any(|g| g.contains("every 15 s")));
    }

    #[test]
    fn shortcut_row_handles_unavailable_and_issue_override() {
        let missing = shortcut_row(None, None);
        assert_eq!(missing.detail, "Disabled");
        assert!(!missing.editable);
        assert!(!missing.enabled);

        let blocked = shortcut_row(None, Some("Wayland unsupported"));
        assert_eq!(blocked.detail, "Wayland unsupported");
        assert!(!blocked.editable);
    }

    #[test]
    fn theme_mode_roundtrips_and_defaults_to_system() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "hexa-theme-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        std::fs::create_dir(&dir)?;
        let cfg = dir.join("config.toml");
        assert_eq!(load_theme_mode(&cfg)?, ThemeMode::System);
        save_theme_mode(&cfg, ThemeMode::Dark)?;
        assert_eq!(load_theme_mode(&cfg)?, ThemeMode::Dark);
        save_theme_mode(&cfg, ThemeMode::Light)?;
        assert_eq!(load_theme_mode(&cfg)?, ThemeMode::Light);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }
}
