use anyhow::{Context, Result, anyhow};
use std::{
    process::{Command, ExitStatus},
    thread,
    time::{Duration, Instant},
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

fn run_bounded(command: Command, action: &str) -> Result<()> {
    let status = wait_bounded(command, action)?;
    anyhow::ensure!(
        status.success(),
        "{action} failed with exit status {status}"
    );
    Ok(())
}

fn wait_bounded(mut command: Command, action: &str) -> Result<ExitStatus> {
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {action}"))?;
    let started = Instant::now();
    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("waiting for {action}"))?
        {
            return Ok(status);
        }
        if started.elapsed() >= COMMAND_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow!("{action} timed out"));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(target_os = "macos")]
pub(super) fn lock() -> Result<()> {
    use crate::macos_key_access::{LOCK_ARG, PERMISSION_DENIED, settings_name};

    // Core Graphics can keep the previous permission verdict in the resident app.
    let executable = std::env::current_exe().context("Finding HexaAgent for screen lock")?;
    let mut command = Command::new(executable);
    command.arg(LOCK_ARG);
    let status = wait_bounded(command, "macOS screen lock")?;
    if status.code() == Some(i32::from(PERMISSION_DENIED)) {
        return Err(anyhow!(
            "Enable HexaAgent in System Settings → Privacy & Security → {} to lock the screen",
            settings_name()
        ));
    }
    anyhow::ensure!(
        status.success(),
        "macOS screen lock failed with exit status {status}"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn shutdown() -> Result<()> {
    macos_system_event("shut down", "macOS shutdown")
}

#[cfg(target_os = "macos")]
pub(super) fn restart() -> Result<()> {
    macos_system_event("restart", "macOS restart")
}

#[cfg(target_os = "macos")]
fn macos_system_event(verb: &str, action: &str) -> Result<()> {
    let script = format!(
        "with timeout of 10 seconds\n tell application \"System Events\" to {verb}\nend timeout"
    );
    let mut command = Command::new("/usr/bin/osascript");
    command.args(["-e", &script]);
    run_bounded(command, action)
}

#[cfg(target_os = "macos")]
pub(super) fn sleep() -> Result<()> {
    let mut command = Command::new("/usr/bin/pmset");
    command.arg("sleepnow");
    run_bounded(command, "macOS sleep")
}

#[cfg(target_os = "macos")]
pub(super) fn display_off() -> Result<()> {
    let mut command = Command::new("/usr/bin/pmset");
    command.arg("displaysleepnow");
    run_bounded(command, "macOS display off")
}

#[cfg(windows)]
pub(super) fn lock() -> Result<()> {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn LockWorkStation() -> i32;
    }
    // SAFETY: LockWorkStation has no arguments and is provided by user32.
    if unsafe { LockWorkStation() } == 0 {
        Err(anyhow!("Windows could not lock the workstation"))
    } else {
        Ok(())
    }
}

#[cfg(windows)]
pub(super) fn shutdown() -> Result<()> {
    windows_shutdown_exe(&["/s", "/t", "0"], "Windows shutdown")
}

#[cfg(windows)]
pub(super) fn restart() -> Result<()> {
    windows_shutdown_exe(&["/r", "/t", "0"], "Windows restart")
}

#[cfg(windows)]
fn windows_shutdown_exe(args: &[&str], action: &str) -> Result<()> {
    use std::{
        ffi::OsString,
        os::windows::{ffi::OsStringExt, process::CommandExt},
        path::PathBuf,
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const BUFFER_LEN: u32 = 32_768;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }

    let mut buffer = vec![0u16; BUFFER_LEN as usize];
    // SAFETY: The buffer is writable and its capacity is passed to the API.
    let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), BUFFER_LEN) };
    if length == 0 || length >= BUFFER_LEN {
        return Err(anyhow!("could not locate the Windows system directory"));
    }
    let directory = OsString::from_wide(&buffer[..length as usize]);
    let executable = PathBuf::from(directory).join("shutdown.exe");
    let mut command = Command::new(executable);
    command.args(args).creation_flags(CREATE_NO_WINDOW);
    run_bounded(command, action)
}

#[cfg(windows)]
pub(super) fn sleep() -> Result<()> {
    use ::windows::Win32::System::Power::SetSuspendState;

    // SAFETY: `SetSuspendState(false, false, false)` requests normal S3/Modern Standby sleep.
    let suspended = unsafe { SetSuspendState(false, false, false) }.as_bool();
    anyhow::ensure!(suspended, "Windows could not enter sleep mode");
    Ok(())
}

#[cfg(windows)]
pub(super) fn display_off() -> Result<()> {
    use ::windows::Win32::{
        Foundation::{LPARAM, WPARAM},
        UI::WindowsAndMessaging::{HWND_BROADCAST, PostMessageW, SC_MONITORPOWER, WM_SYSCOMMAND},
    };

    const MONITOR_OFF: isize = 2;
    // SAFETY: Asynchronous broadcast of standard WM_SYSCOMMAND/SC_MONITORPOWER avoids hanging.
    unsafe {
        PostMessageW(
            HWND_BROADCAST,
            WM_SYSCOMMAND,
            WPARAM(SC_MONITORPOWER as usize),
            LPARAM(MONITOR_OFF),
        )
    }
    .context("Windows could not turn off the display")
}

#[cfg(target_os = "linux")]
pub(super) fn lock() -> Result<()> {
    let mut command = Command::new("loginctl");
    command.args(["lock-session", "auto"]);
    run_bounded(command, "Linux session lock")
}

#[cfg(target_os = "linux")]
pub(super) fn shutdown() -> Result<()> {
    linux_systemctl("poweroff", "Linux shutdown")
}

#[cfg(target_os = "linux")]
pub(super) fn restart() -> Result<()> {
    linux_systemctl("reboot", "Linux restart")
}

#[cfg(target_os = "linux")]
pub(super) fn sleep() -> Result<()> {
    linux_systemctl("suspend", "Linux sleep")
}

#[cfg(target_os = "linux")]
fn linux_systemctl(verb: &str, action: &str) -> Result<()> {
    let mut command = Command::new("systemctl");
    command.args(["--no-ask-password", "--check-inhibitors=yes", verb]);
    run_bounded(command, action)
}

#[cfg(target_os = "linux")]
pub(super) fn display_off() -> Result<()> {
    // ponytail: try native X11 or compositor DPMS commands without adding a Wayland protocol dep.
    let candidates: &[(&str, &[&str])] = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        &[
            ("kscreen-doctor", &["--dpms", "off"]),
            ("hyprctl", &["dispatch", "dpms", "off"]),
            ("swaymsg", &["output", "*", "dpms", "off"]),
            ("wlr-randr", &["--output", "*", "--off"]),
        ]
    } else {
        &[("xset", &["dpms", "force", "off"])]
    };
    let mut last_err = None;
    for (program, args) in candidates {
        let mut command = Command::new(program);
        command.args(*args);
        match run_bounded(command, "Linux display off") {
            Ok(()) => return Ok(()),
            Err(error) => last_err = Some(error),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("No supported Linux display-off utility found")))
}
