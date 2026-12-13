use anyhow::Result;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginStartup {
    Enabled,
    Disabled,
    #[cfg(target_os = "linux")]
    External,
    #[cfg(windows)]
    NeedsApproval,
}

#[cfg(target_os = "linux")]
mod platform {
    use super::LoginStartup;
    use anyhow::{Context, Result, bail};
    use std::{
        env, fs,
        path::{Path, PathBuf},
    };

    const MANAGED_NAME: &str = "hexa-agent-startup.desktop";
    const MANUAL_NAME: &str = "hexa-agent.desktop";
    const MARKER: &str = "# Managed by HexaAgent";

    fn flatpak_id() -> Option<String> {
        env::var("FLATPAK_ID").ok().filter(|id| !id.is_empty())
    }

    fn autostart_dir() -> Result<PathBuf> {
        // Inside Flatpak, XDG_CONFIG_HOME points into ~/.var/app/<id>/config,
        // while --filesystem=xdg-config/autostart:create exposes the host's
        // autostart directory under $HOME/.config/autostart.
        let base = if flatpak_id().is_some() {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".config"))
        } else {
            env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .or_else(|| {
                    env::var_os("HOME")
                        .map(PathBuf::from)
                        .filter(|home| home.is_absolute())
                        .map(|home| home.join(".config"))
                })
        }
        .context("Set XDG_CONFIG_HOME or HOME to an absolute path")?;
        Ok(base.join("autostart"))
    }

    fn read_entry(path: &Path) -> Result<Option<String>> {
        match fs::read_to_string(path) {
            Ok(content) => Ok(Some(content)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("Read XDG autostart entry"),
        }
    }

    fn is_active(content: &str) -> bool {
        let entry = content
            .lines()
            .map(str::trim)
            .skip_while(|line| *line != "[Desktop Entry]")
            .skip(1)
            .take_while(|line| !line.starts_with('['));
        let mut runs_agent = false;
        for line in entry {
            if matches!(line, "Hidden=true" | "X-GNOME-Autostart-enabled=false") {
                return false;
            }
            if let Some(command) = line.strip_prefix("Exec=") {
                let mut args = command.split_whitespace();
                runs_agent = match args.next() {
                    Some("hexa-agent" | "/usr/bin/hexa-agent") => args.next() == Some("--desktop"),
                    Some("flatpak" | "/usr/bin/flatpak") => {
                        args.next() == Some("run")
                            && args.next().is_some_and(|id| !id.starts_with('-'))
                            && args.next() == Some("--desktop")
                    }
                    _ => false,
                };
            }
        }
        runs_agent
    }

    fn has_active_manual_entry(dir: &Path) -> Result<bool> {
        Ok(read_entry(&dir.join(MANUAL_NAME))?
            .as_deref()
            .is_some_and(is_active))
    }

    pub fn read() -> Result<LoginStartup> {
        let dir = autostart_dir()?;
        if has_active_manual_entry(&dir)? {
            return Ok(LoginStartup::External);
        }
        Ok(match read_entry(&dir.join(MANAGED_NAME))? {
            Some(content) if is_active(&content) && !is_managed(&content) => LoginStartup::External,
            Some(content) if is_active(&content) => LoginStartup::Enabled,
            _ => LoginStartup::Disabled,
        })
    }

    fn is_managed(content: &str) -> bool {
        content.lines().any(|line| line.trim() == MARKER)
    }

    pub fn set(enabled: bool, _config: &Path) -> Result<()> {
        let dir = autostart_dir()?;
        if has_active_manual_entry(&dir)? {
            bail!("Manage the existing HexaAgent launcher in your desktop's startup apps");
        }
        let path = dir.join(MANAGED_NAME);
        let entry = read_entry(&path)?;
        if entry.as_deref().is_some_and(|content| !is_managed(content)) {
            bail!("This XDG autostart entry is managed by another application");
        }
        if !enabled {
            if entry.as_deref().is_some_and(is_managed) {
                match fs::remove_file(path) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                    result => result.context("Remove XDG autostart entry")?,
                }
            }
            return Ok(());
        }
        if !entry.as_deref().is_some_and(is_active) {
            fs::create_dir_all(&dir).context("Create XDG autostart directory")?;
            let exec = match flatpak_id() {
                Some(id) => format!("flatpak run {id} --desktop --background"),
                None => "hexa-agent --desktop --background".to_string(),
            };
            let content = format!(
                "{MARKER}\n[Desktop Entry]\nType=Application\nName=HexaAgent\nExec={exec}\nTerminal=false\n"
            );
            crate::atomic_file::replace(&path, content.as_bytes())
                .context("Write XDG autostart entry")?;
        }
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::super::notifications::Notifications;
    use super::LoginStartup;
    use anyhow::Result;
    use std::path::Path;

    pub fn read() -> Result<LoginStartup> {
        if !Notifications::startup_shortcut_exists()? {
            return Ok(LoginStartup::Disabled);
        }
        Ok(if Notifications::startup_disabled_by_system()? {
            LoginStartup::NeedsApproval
        } else {
            LoginStartup::Enabled
        })
    }

    pub fn set(enabled: bool, config: &Path) -> Result<()> {
        Notifications::set_startup_shortcut(enabled, config)
    }

    pub fn open_settings() -> Result<()> {
        Notifications::open_startup_settings()
    }
}

#[cfg(any(windows, target_os = "linux"))]
pub fn read() -> Result<LoginStartup> {
    platform::read()
}

#[cfg(any(windows, target_os = "linux"))]
pub fn set(enabled: bool, config: &Path) -> Result<()> {
    platform::set(enabled, config)
}

#[cfg(windows)]
pub fn open_settings() -> Result<()> {
    platform::open_settings()
}
