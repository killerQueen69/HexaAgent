use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

pub const DEFAULT_HOTKEY: &str = "Ctrl+Shift+M";
const LEGACY_DEFAULT: &str = "Ctrl+Alt+Shift+M";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HaBinding {
    pub chord: String,
    pub entity_id: String,
    pub action: crate::home_assistant::Action,
    #[serde(default)]
    pub notify: bool,
}
#[derive(Deserialize)]
struct Config {
    hotkey: Option<String>,
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub fn parse_native(binding: &str) -> Result<global_hotkey::hotkey::HotKey> {
    use global_hotkey::hotkey::{Code, HotKey};

    let hotkey = binding
        .parse::<HotKey>()
        .context("Invalid global shortcut")?;
    anyhow::ensure!(
        !matches!(
            hotkey.key,
            Code::AudioVolumeDown
                | Code::AudioVolumeUp
                | Code::AudioVolumeMute
                | Code::MediaPlay
                | Code::MediaPause
                | Code::MediaPlayPause
                | Code::MediaStop
                | Code::MediaTrackNext
                | Code::MediaTrackPrevious
                | Code::MediaFastForward
                | Code::MediaRewind
        ),
        "Choose a keyboard shortcut without a media or volume key"
    );
    let function_key = hotkey
        .key
        .to_string()
        .strip_prefix('F')
        .and_then(|n| n.parse::<u8>().ok())
        .is_some_and(|n| (1..=24).contains(&n));
    anyhow::ensure!(
        !hotkey.mods.is_empty() || function_key,
        "Choose a modifier plus a key, or a function key"
    );
    Ok(hotkey)
}

// A UI preference is kept separately from MQTT credentials and installer-owned
// config.toml, so a reinstall cannot silently reset the selected shortcut.
pub fn load(path: &Path) -> Result<String> {
    match fs::read(path.with_file_name("hotkey.json")) {
        Ok(bytes) => {
            return serde_json::from_slice::<String>(&bytes).context("Invalid hotkey.json");
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let cfg: Config = match fs::read_to_string(path) {
        Ok(s) => toml::from_str(&s).map_err(|_| anyhow::anyhow!("Invalid config.toml"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config { hotkey: None },
        Err(e) => return Err(e.into()),
    };
    let binding = cfg.hotkey.as_deref().unwrap_or(DEFAULT_HOTKEY).trim();
    // The exact old example default migrates once, unless the user chose it in the menu.
    Ok(if binding == LEGACY_DEFAULT {
        DEFAULT_HOTKEY
    } else {
        binding
    }
    .to_owned())
}
pub fn save(path: &Path, binding: &str) -> Result<()> {
    let dest = path.with_file_name("hotkey.json");
    crate::atomic_file::replace(&dest, &serde_json::to_vec(binding)?)?;
    Ok(())
}

pub fn load_ha(path: &Path) -> Result<Vec<HaBinding>> {
    let file = path.with_file_name("ha-shortcuts.json");
    match fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("Invalid ha-shortcuts.json"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

pub fn save_ha(path: &Path, bindings: &[HaBinding]) -> Result<()> {
    let file = path.with_file_name("ha-shortcuts.json");
    crate::atomic_file::replace(&file, &serde_json::to_vec(bindings)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_migration_and_persistence() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "hexa-agent-hotkey-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");
        let result = (|| -> Result<()> {
            fs::write(&path, "node = 'mac'\n")?;
            assert_eq!(load(&path)?, DEFAULT_HOTKEY);
            fs::write(&path, "hotkey = 'Ctrl+Alt+Shift+M'\n")?;
            assert_eq!(load(&path)?, DEFAULT_HOTKEY);
            fs::write(&path, "hotkey = 'Ctrl+Shift+F9'\n")?;
            assert_eq!(load(&path)?, "Ctrl+Shift+F9");
            save(&path, LEGACY_DEFAULT)?;
            assert_eq!(load(&path)?, LEGACY_DEFAULT);
            save(&path, "")?;
            assert_eq!(load(&path)?, "");
            assert_eq!(fs::read_to_string(&path)?, "hotkey = 'Ctrl+Shift+F9'\n");
            assert!(load_ha(&path)?.is_empty());
            let bindings = [
                HaBinding {
                    chord: "Ctrl+Shift+L".into(),
                    entity_id: "light.desk".into(),
                    action: crate::home_assistant::Action::Toggle,
                    notify: true,
                },
                HaBinding {
                    chord: "Ctrl+Shift+D".into(),
                    entity_id: "binary_sensor.front_door".into(),
                    action: crate::home_assistant::Action::Read,
                    notify: false,
                },
            ];
            save_ha(&path, &bindings)?;
            assert_eq!(load_ha(&path)?, bindings);
            save_ha(&path, &bindings[1..])?;
            assert_eq!(load_ha(&path)?, bindings[1..]);
            // Legacy JSON without `notify` field defaults to false.
            fs::write(
                path.with_file_name("ha-shortcuts.json"),
                br#"[{"chord":"Ctrl+Shift+L","entity_id":"light.desk","action":"toggle"}]"#,
            )?;
            let legacy = load_ha(&path)?;
            assert_eq!(legacy.len(), 1);
            assert!(!legacy[0].notify);
            assert_eq!(load(&path)?, "");
            Ok(())
        })();
        let _ = fs::remove_dir_all(dir);
        result
    }
}
