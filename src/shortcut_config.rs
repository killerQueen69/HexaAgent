use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HaBinding {
    pub chord: String,
    pub entity_id: String,
    pub action: crate::home_assistant::Action,
    #[serde(default)]
    pub notify: bool,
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
    fn ha_shortcuts_persistence() -> Result<()> {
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
            fs::write(
                path.with_file_name("ha-shortcuts.json"),
                r#"[{"chord":"Ctrl+Shift+L","entity_id":"light.desk","action":"toggle"}]"#,
            )?;
            let loaded = load_ha(&path)?;
            assert_eq!(loaded.len(), 1);
            assert!(!loaded[0].notify);
            Ok(())
        })();
        fs::remove_dir_all(dir)?;
        result
    }
}
