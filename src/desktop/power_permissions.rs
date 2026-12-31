use anyhow::{Context, Result, bail};

#[derive(Clone, Copy, Default)]
pub(super) struct Requests {
    pub lock: bool,
    pub shutdown: bool,
    pub sleep: bool,
    pub restart: bool,
    pub display_off: bool,
}

impl Requests {
    pub(super) fn any(self) -> bool {
        self.lock || self.shutdown || self.sleep || self.restart || self.display_off
    }
}

#[cfg(target_os = "macos")]
pub(super) fn request(req: Requests) -> Result<Option<&'static str>> {
    use std::time::Duration;

    if req.shutdown || req.restart {
        // Reading System Events' version sends a real, harmless Apple Event.
        let result = run_bounded(
            "/usr/bin/osascript",
            &["-e", "tell application \"System Events\" to get version"],
            Duration::from_secs(40),
        );
        let result = match result {
            Ok(result) => result,
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                bail!(
                    "System Events Automation permission request timed out. Allow HexaAgent to control System Events in System Settings > Privacy & Security > Automation, then save again."
                );
            }
            Err(error) => {
                return Err(error).context("Could not check Automation access to System Events");
            }
        };
        if !result.status.success() {
            bail!(
                "Shutdown and restart need Automation access to System Events. Enable HexaAgent in System Settings > Privacy & Security > Automation, then allow System Events. {}",
                concise_stderr(&result.stderr)
            );
        }
    }

    if (req.sleep || req.display_off) && !std::path::Path::new("/usr/bin/pmset").exists() {
        bail!("macOS sleep and display-off controls require /usr/bin/pmset.");
    }

    // Save the preference now; the caller opens the privacy settings pane and
    // checks authorization again when the agent receives a Lock command.
    Ok(req
        .lock
        .then(super::macos_setup::missing_media_permission)
        .flatten())
}

#[cfg(target_os = "windows")]
pub(super) fn request(req: Requests) -> Result<Option<&'static str>> {
    use std::time::Duration;

    if req.lock || req.display_off {
        // Locking and turning off the display use the signed-in desktop and need no elevation.
        let session = std::env::var("SESSIONNAME").unwrap_or_default();
        if session.eq_ignore_ascii_case("services") {
            bail!(
                "Lock and display-off require a signed-in interactive desktop session; run HexaAgent from your desktop."
            );
        }
    }

    if req.sleep {
        use ::windows::Win32::System::Power::IsPwrSuspendAllowed;
        // SAFETY: Read-only OS power capability query taking no arguments.
        if !unsafe { IsPwrSuspendAllowed() }.as_bool() {
            bail!("Sleep is disabled or unsupported by Windows power policy on this computer.");
        }
    }

    if req.shutdown || req.restart {
        let result = run_bounded(
            "whoami.exe",
            &["/priv", "/fo", "csv", "/nh"],
            Duration::from_secs(5),
        )
        .context("Could not inspect the Windows shutdown privilege")?;
        if !result.status.success() {
            bail!(
                "Could not inspect Windows shutdown permissions. Check that whoami.exe is available and retry."
            );
        }
        let output = String::from_utf8_lossy(&result.stdout);
        if !output.lines().any(|line| {
            line.to_ascii_lowercase()
                .contains("\"seshutdownprivilege\"")
        }) {
            bail!(
                "Shutdown and restart are not permitted for this account. Ask an administrator to grant the Windows policy ‘Shut down the system’ (SeShutdownPrivilege), then sign out and back in."
            );
        }
    }

    Ok(None)
}

#[cfg(target_os = "linux")]
pub(super) fn request(req: Requests) -> Result<Option<&'static str>> {
    use std::time::Duration;

    let session = run_bounded(
        "loginctl",
        &[
            "show-session",
            "auto",
            "--property=Id",
            "--property=Active",
            "--property=Type",
        ],
        Duration::from_secs(5),
    )
    .context("Could not inspect the current systemd-logind session")?;
    if !session.status.success() {
        bail!(
            "No active systemd-logind session was found. Run HexaAgent from a signed-in desktop session."
        );
    }
    let session = String::from_utf8_lossy(&session.stdout);
    let property = |name: &str| {
        session
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}=")))
            .unwrap_or("")
    };
    if property("Id").is_empty() || property("Active") != "yes" {
        bail!(
            "The current systemd-logind session is not active. Run HexaAgent from the active signed-in session."
        );
    }
    if (req.lock || req.display_off) && !matches!(property("Type"), "x11" | "wayland") {
        bail!("Lock and display-off require an active X11 or Wayland desktop session.");
    }

    for (enabled, method, label) in [
        (req.shutdown, "CanPowerOff", "Power-off"),
        (req.restart, "CanReboot", "Restart"),
        (req.sleep, "CanSuspend", "Sleep"),
    ] {
        if enabled {
            check_logind_policy(method, label)?;
        }
    }

    Ok(None)
}

#[cfg(target_os = "linux")]
fn check_logind_policy(method: &str, label: &str) -> Result<()> {
    use std::time::Duration;

    let result = run_bounded(
        "busctl",
        &[
            "--system",
            "call",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            method,
        ],
        Duration::from_secs(5),
    )
    .with_context(|| format!("Could not inspect the logind {method} policy"))?;
    if !result.status.success() {
        bail!(
            "Could not read logind {method} policy. Check that systemd-logind and busctl are available."
        );
    }
    let policy = String::from_utf8_lossy(&result.stdout);
    let policy = policy
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_matches('"');
    if policy != "yes" {
        bail!(
            "{label} is restricted by the system polkit policy ({method}={policy}). Ask your administrator to allow this signed-in user or session."
        );
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub(super) fn request(_req: Requests) -> Result<Option<&'static str>> {
    bail!("Power controls are unsupported on this platform.");
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn run_bounded(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::{process::Command, thread, time::Instant};

    let mut command = Command::new(program);
    command
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            return child.wait_with_output();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{program} timed out"),
            ));
        }
        thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(target_os = "macos")]
fn concise_stderr(stderr: &[u8]) -> String {
    let detail = String::from_utf8_lossy(stderr).trim().to_owned();
    if detail.is_empty() {
        String::new()
    } else {
        format!("Details: {detail}")
    }
}
