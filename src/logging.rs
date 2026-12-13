use std::{
    fmt, fs,
    io::Write,
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
pub(crate) struct RetryLog(bool);

impl RetryLog {
    pub(crate) fn failure(&mut self, path: &Path, message: fmt::Arguments<'_>) {
        if !self.0 {
            self.0 = true;
            log(path, &message.to_string());
        }
    }

    pub(crate) fn recovered(&mut self) {
        self.0 = false;
    }
}

pub(crate) fn format_panic(
    thread_name: Option<&str>,
    location: Option<(&str, u32, u32)>,
    payload: &str,
) -> String {
    let thread = thread_name.unwrap_or("unnamed");
    match location {
        Some((file, line, col)) => {
            format!("Panic in thread '{thread}' at {file}:{line}:{col}: {payload}")
        }
        None => format!("Panic in thread '{thread}': {payload}"),
    }
}

pub(crate) fn install_panic_hook(config_path: std::path::PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic>");
        let current = std::thread::current();
        let location = info
            .location()
            .map(|loc| (loc.file(), loc.line(), loc.column()));
        log(
            &config_path,
            &format_panic(current.name(), location, payload),
        );
        previous(info);
    }));
}

pub(crate) fn log(path: &Path, message: &str) {
    // Multiple threads may log; serialize rotation and append in this process.
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let file = path.with_file_name("agent.log");
    if fs::metadata(&file)
        .map(|m| m.len() >= 512 * 1024)
        .unwrap_or(false)
    {
        let old = path.with_file_name("agent.log.1");
        let _ = fs::remove_file(&old);
        let _ = fs::rename(&file, &old);
    }
    let result = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)?;
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        writeln!(f, "{secs} {message}")
    })();
    if result.is_err() {
        eprintln!("{message}");
    }
}

pub(crate) fn open_log(config_path: &Path) -> anyhow::Result<()> {
    let file = config_path.with_file_name("agent.log");
    if !file.exists() {
        let _ = fs::OpenOptions::new().create(true).append(true).open(&file);
    }
    open_path(&file)
}

pub(crate) fn open_path(target: &Path) -> anyhow::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use anyhow::Context;
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("open")
            .arg(target)
            .status()
            .with_context(|| format!("Could not open {}", target.display()))?;
        anyhow::ensure!(status.success(), "Could not open {}", target.display());
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let status = std::process::Command::new("xdg-open")
            .arg(target)
            .status()
            .with_context(|| format!("Could not open {}", target.display()))?;
        anyhow::ensure!(status.success(), "Could not open {}", target.display());
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
            core::{PCWSTR, w},
        };
        let wide: Vec<u16> = target
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 path passed to `ShellExecuteW`.
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        anyhow::ensure!(
            result.0 as usize > 32,
            "Could not open {}",
            target.display()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_error_is_logged_once_until_recovery() {
        let directory = std::env::temp_dir().join(format!("hexa-agent-log-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let config = directory.join("config.toml");
        let mut retry = RetryLog::default();
        retry.failure(&config, format_args!("first failure"));
        retry.failure(&config, format_args!("repeated failure"));
        retry.recovered();
        retry.failure(&config, format_args!("new failure"));
        let log = fs::read_to_string(directory.join("agent.log"));
        fs::remove_dir_all(directory).unwrap();
        let log = log.unwrap();
        assert_eq!(log.lines().count(), 2);
        assert!(log.contains("first failure"));
        assert!(log.contains("new failure"));
    }

    #[test]
    fn format_panic_includes_thread_location_and_payload() {
        assert_eq!(
            format_panic(Some("worker"), Some(("src/main.rs", 42, 7)), "boom"),
            "Panic in thread 'worker' at src/main.rs:42:7: boom"
        );
        assert_eq!(
            format_panic(None, None, "oops"),
            "Panic in thread 'unnamed': oops"
        );
    }
}
