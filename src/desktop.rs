//! Native desktop entry point and launch configuration.
#[cfg(any(target_os = "macos", target_os = "linux"))]
use anyhow::Context;
use anyhow::Result;
use std::{ffi::OsString, path::PathBuf};

mod commands_dialog;
mod dialog_canvas;
mod event_loop;
mod file_picker;
mod focus_target;
mod ha_dialog;
mod indicator;
#[cfg(any(windows, target_os = "linux"))]
mod login_startup;
#[cfg(target_os = "macos")]
mod macos_setup;
mod mic_icon;
mod mqtt_dialog;
mod notifications;
mod power_permissions;
mod recorder;
mod setup_dialog;
mod shortcut;
#[cfg(has_ui_probe)]
#[rustfmt::skip]
mod ui_probe;
#[cfg(unix)]
mod unix_signal;
mod wake_adapter;
#[cfg(windows)]
mod windows_shortcut;

pub(crate) fn run() -> Result<()> {
    let mut argument = None;
    let mut background = false;
    for value in std::env::args_os().skip(1) {
        if value == "--background"
            || value.to_str().is_some_and(|s| {
                s.eq_ignore_ascii_case("-Embedding") || s.eq_ignore_ascii_case("/Embedding")
            })
        {
            background = true;
        } else if argument.is_none() {
            argument = Some(value);
        }
    }
    #[cfg(target_os = "linux")]
    let desktop = argument.as_deref() == Some(std::ffi::OsStr::new("--desktop"));
    let path = config_path(argument)?;
    crate::logging::install_panic_hook(path.clone());
    event_loop::run(
        path,
        background,
        #[cfg(target_os = "linux")]
        desktop,
    )
}

pub(crate) fn run_upgrade_stop() -> std::process::ExitCode {
    let argument = std::env::args_os()
        .skip(1)
        .find(|value| value != crate::instance::UPGRADE_STOP_ARG && value != "--background");
    let path = match config_path(argument) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("{error:#}");
            return std::process::ExitCode::FAILURE;
        }
    };
    match crate::instance::request_upgrade_stop(&path, std::time::Duration::from_secs(6)) {
        Ok(crate::instance::StopOutcome::Stopped) => std::process::ExitCode::SUCCESS,
        Ok(crate::instance::StopOutcome::NotRunning) => std::process::ExitCode::from(3),
        Err(error) => {
            eprintln!("{error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

pub(crate) fn run_uninstall_cleanup() -> std::process::ExitCode {
    #[cfg(windows)]
    notifications::unregister_com_server();
    let argument = std::env::args_os()
        .skip(1)
        .find(|value| value != crate::uninstall::UNINSTALL_CLEANUP_ARG && value != "--background");
    let path = match resolve_config_path(argument, false) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("{error:#}");
            return std::process::ExitCode::FAILURE;
        }
    };
    crate::uninstall::run(&path)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn desktop_config(directory: PathBuf, create_dir: bool) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;

    if create_dir {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
            .with_context(|| format!("Could not create {}", directory.display()))?;
    }
    Ok(directory.join("config.toml"))
}

fn config_path(argument: Option<OsString>) -> Result<PathBuf> {
    resolve_config_path(argument, true)
}

fn resolve_config_path(argument: Option<OsString>, create_dir: bool) -> Result<PathBuf> {
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = create_dir;
    #[cfg(target_os = "linux")]
    if argument.as_deref() == Some(std::ffi::OsStr::new("--desktop")) {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|home| home.join(".config"))
            })
            .context("Set XDG_CONFIG_HOME or HOME to an absolute path")?;
        return desktop_config(base.join("HexaAgent"), create_dir);
    }
    if let Some(path) = argument {
        return Ok(path.into());
    }
    #[cfg(target_os = "macos")]
    if objc2_foundation::NSBundle::mainBundle()
        .bundleIdentifier()
        .is_some()
    {
        let home = objc2_foundation::NSHomeDirectory().to_string();
        let support = PathBuf::from(home).join("Library/Application Support");
        return desktop_config(support.join("HexaAgent"), create_dir);
    }
    Ok(PathBuf::from("config.toml"))
}
