//! Linux desktop widget integration helpers (KDE Plasma 6 Plasmoid & GNOME Shell Quick Settings).

use anyhow::{Context, Result, bail};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const PLASMOID_ID: &str = "homes.hexatech.hexaagent";
const GNOME_EXT_UUID: &str = "hexa-agent@hexatech.homes";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopEnv {
    Kde,
    Gnome,
    Other,
}

pub fn detect_desktop() -> DesktopEnv {
    let raw = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let lower = raw.to_ascii_lowercase();
    if lower.contains("kde") || lower.contains("plasma") {
        DesktopEnv::Kde
    } else if lower.contains("gnome") || lower.contains("ubuntu") {
        DesktopEnv::Gnome
    } else {
        DesktopEnv::Other
    }
}

fn asset_root() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from("/usr/share/hexa-agent/widgets"),
        PathBuf::from("/app/share/hexa-agent/widgets"),
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("widgets")))
            .unwrap_or_default(),
    ];
    candidates.into_iter().find(|p| p.is_dir())
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .context("HOME environment variable is not set")
}

#[allow(dead_code)]
pub fn is_native_widget_installed() -> bool {
    match detect_desktop() {
        DesktopEnv::Kde => {
            Path::new("/usr/share/plasma/plasmoids")
                .join(PLASMOID_ID)
                .is_dir()
                || home_dir()
                    .map(|h| {
                        h.join(".local/share/plasma/plasmoids")
                            .join(PLASMOID_ID)
                            .is_dir()
                    })
                    .unwrap_or(false)
        }
        DesktopEnv::Gnome => home_dir()
            .map(|h| {
                h.join(".local/share/gnome-shell/extensions")
                    .join(GNOME_EXT_UUID)
                    .is_dir()
            })
            .unwrap_or(false),
        DesktopEnv::Other => false,
    }
}

#[allow(dead_code)]
pub fn status_summary() -> &'static str {
    match detect_desktop() {
        DesktopEnv::Kde => {
            if is_native_widget_installed() {
                "KDE Plasma 6 widget installed (Add Widgets → HexaAgent)"
            } else {
                "KDE Plasma 6 widget available to install"
            }
        }
        DesktopEnv::Gnome => {
            if is_native_widget_installed() {
                "GNOME Quick Settings extension installed"
            } else {
                "GNOME Quick Settings extension available to install"
            }
        }
        DesktopEnv::Other => "Use `hexa-agent widget` CLI or Waybar module for panel integration",
    }
}

pub fn install_native_widget() -> Result<String> {
    let root = asset_root()
        .context("Bundled Linux widget assets were not found in /usr/share/hexa-agent/widgets")?;
    let home = home_dir()?;
    match detect_desktop() {
        DesktopEnv::Kde => {
            let src = root.join("plasmoid").join(PLASMOID_ID);
            let dst = home.join(".local/share/plasma/plasmoids").join(PLASMOID_ID);
            copy_dir_all(&src, &dst)?;
            Ok("Installed KDE Plasma 6 widget. Right-click panel or desktop → Add Widgets → HexaAgent.".into())
        }
        DesktopEnv::Gnome => {
            let src = root.join("gnome-extension").join(GNOME_EXT_UUID);
            let dst = home
                .join(".local/share/gnome-shell/extensions")
                .join(GNOME_EXT_UUID);
            copy_dir_all(&src, &dst)?;
            let _ = Command::new("gnome-extensions")
                .args(["enable", GNOME_EXT_UUID])
                .status();
            Ok("Installed GNOME Quick Settings extension. Log out and back in if it does not appear immediately.".into())
        }
        DesktopEnv::Other => {
            bail!("No KDE or GNOME session detected; use `hexa-agent widget` CLI / Waybar.")
        }
    }
}

#[allow(dead_code)]
pub fn uninstall_native_widget() -> Result<String> {
    let home = home_dir()?;
    match detect_desktop() {
        DesktopEnv::Kde => {
            let dst = home.join(".local/share/plasma/plasmoids").join(PLASMOID_ID);
            if dst.exists() {
                fs::remove_dir_all(&dst)?;
            }
            Ok("Removed user KDE Plasma widget.".into())
        }
        DesktopEnv::Gnome => {
            let _ = Command::new("gnome-extensions")
                .args(["disable", GNOME_EXT_UUID])
                .status();
            let dst = home
                .join(".local/share/gnome-shell/extensions")
                .join(GNOME_EXT_UUID);
            if dst.exists() {
                fs::remove_dir_all(&dst)?;
            }
            Ok("Removed GNOME Quick Settings extension.".into())
        }
        DesktopEnv::Other => Ok("Nothing to remove.".into()),
    }
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    if !src.is_dir() {
        bail!("Missing widget asset directory: {}", src.display());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
