#[cfg(windows)]
use super::windows_shortcut::{self, Manager as GlobalHotKeyManager};
use crate::{
    logging::log, plugins::protocol::PluginId, shortcut_config, shortcut_config::HaBinding,
};
use anyhow::{Context, Result};
use global_hotkey::{GlobalHotKeyEvent, hotkey::HotKey};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use global_hotkey::{GlobalHotKeyManager, HotKeyState};
use std::path::Path;

// One native registration manager on the UI thread. A failed replacement leaves
// the previous shortcut registered. No global keyboard hook is needed.
pub(super) struct Shortcut {
    manager: GlobalHotKeyManager,
    ha: Vec<HaRegistration>,
    plugins: Vec<PluginRegistration>,
}

struct HaRegistration {
    binding: HaBinding,
    key: HotKey,
    #[cfg(target_os = "macos")]
    held: bool,
}

struct PluginRegistration {
    plugin_id: PluginId,
    id: String,
    key: HotKey,
    #[cfg(target_os = "macos")]
    held: bool,
}

impl Shortcut {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            manager: GlobalHotKeyManager::new().context("Cannot initialize global shortcuts")?,
            #[cfg(windows)]
            manager: GlobalHotKeyManager,
            ha: Vec::new(),
            plugins: Vec::new(),
        })
    }

    pub(super) fn replace_ha(
        &mut self,
        old: Option<&HaBinding>,
        new: Option<HaBinding>,
    ) -> Result<()> {
        let old_index = old.and_then(|binding| {
            self.ha
                .iter()
                .position(|registered| &registered.binding == binding)
        });
        let Some(binding) = new else {
            if let Some(index) = old_index {
                self.manager
                    .unregister(self.ha[index].key)
                    .context("Cannot unregister Home Assistant shortcut")?;
                self.ha.remove(index);
            }
            return Ok(());
        };
        let key = shortcut_config::parse_native(&binding.chord)?;
        let id = native_id(key)?;
        anyhow::ensure!(
            self.ha.iter().enumerate().all(|(index, registered)| {
                Some(index) == old_index || native_id(registered.key).ok() != Some(id)
            }) && self
                .plugins
                .iter()
                .all(|registered| native_id(registered.key).ok() != Some(id)),
            "Shortcut already assigned"
        );
        if let Some(index) = old_index {
            let old_key = self.ha[index].key;
            if native_id(old_key)? == id {
                self.ha[index].binding = binding;
                #[cfg(target_os = "macos")]
                {
                    self.ha[index].held = false;
                }
                return Ok(());
            }
        }
        self.manager
            .register(key)
            .context("Cannot register Home Assistant shortcut")?;
        if let Some(index) = old_index {
            if let Err(error) = self.manager.unregister(self.ha[index].key) {
                let _ = self.manager.unregister(key);
                return Err(error).context("Cannot unregister previous Home Assistant shortcut");
            }
            self.ha.remove(index);
        }
        self.ha.push(HaRegistration {
            binding,
            key,
            #[cfg(target_os = "macos")]
            held: false,
        });
        Ok(())
    }

    pub(super) fn set_plugin_hotkey(
        &mut self,
        plugin_id: &PluginId,
        action_id: &str,
        chord: &str,
    ) -> Result<()> {
        let old_index = self
            .plugins
            .iter()
            .position(|r| &r.plugin_id == plugin_id && r.id == action_id);
        let trimmed = chord.trim();
        if trimmed.is_empty() {
            if let Some(index) = old_index {
                let old = self.plugins.remove(index);
                let _ = self.manager.unregister(old.key);
            }
            return Ok(());
        }
        let key = shortcut_config::parse_native(trimmed)?;
        let id = native_id(key)?;
        if let Some(index) = old_index
            && native_id(self.plugins[index].key).ok() == Some(id)
        {
            #[cfg(target_os = "macos")]
            {
                self.plugins[index].held = false;
            }
            return Ok(());
        }
        anyhow::ensure!(
            self.ha.iter().all(|ha| native_id(ha.key).ok() != Some(id))
                && self.plugins.iter().enumerate().all(|(index, reg)| {
                    Some(index) == old_index || native_id(reg.key).ok() != Some(id)
                }),
            "Shortcut already assigned"
        );
        self.manager
            .register(key)
            .context("Cannot register plugin shortcut")?;
        if let Some(index) = old_index {
            if let Err(error) = self.manager.unregister(self.plugins[index].key) {
                let _ = self.manager.unregister(key);
                return Err(error).context("Cannot unregister previous plugin shortcut");
            }
            self.plugins.remove(index);
        }
        self.plugins.push(PluginRegistration {
            plugin_id: plugin_id.clone(),
            id: action_id.to_owned(),
            key,
            #[cfg(target_os = "macos")]
            held: false,
        });
        Ok(())
    }

    pub(super) fn clear_plugin_hotkeys(&mut self, plugin_id: &PluginId) {
        let mut idx = 0;
        while idx < self.plugins.len() {
            if &self.plugins[idx].plugin_id == plugin_id {
                let reg = self.plugins.remove(idx);
                let _ = self.manager.unregister(reg.key);
            } else {
                idx += 1;
            }
        }
    }

    pub(super) fn pressed_ha(&mut self, event: GlobalHotKeyEvent) -> Option<HaBinding> {
        let registration = self
            .ha
            .iter_mut()
            .find(|ha| native_id(ha.key).ok() == Some(event.id))?;
        #[cfg(windows)]
        {
            Some(registration.binding.clone())
        }
        #[cfg(target_os = "linux")]
        {
            (event.state == HotKeyState::Pressed).then(|| registration.binding.clone())
        }
        #[cfg(target_os = "macos")]
        {
            match event.state {
                HotKeyState::Pressed if !registration.held => {
                    registration.held = true;
                    Some(registration.binding.clone())
                }
                HotKeyState::Pressed => None,
                HotKeyState::Released => {
                    registration.held = false;
                    None
                }
            }
        }
    }

    pub(super) fn pressed_plugin(
        &mut self,
        event: GlobalHotKeyEvent,
    ) -> Option<(PluginId, String)> {
        let registration = self
            .plugins
            .iter_mut()
            .find(|reg| native_id(reg.key).ok() == Some(event.id))?;
        #[cfg(windows)]
        {
            Some((registration.plugin_id.clone(), registration.id.clone()))
        }
        #[cfg(target_os = "linux")]
        {
            (event.state == HotKeyState::Pressed)
                .then(|| (registration.plugin_id.clone(), registration.id.clone()))
        }
        #[cfg(target_os = "macos")]
        {
            match event.state {
                HotKeyState::Pressed if !registration.held => {
                    registration.held = true;
                    Some((registration.plugin_id.clone(), registration.id.clone()))
                }
                HotKeyState::Pressed => None,
                HotKeyState::Released => {
                    registration.held = false;
                    None
                }
            }
        }
    }
}

pub(super) fn shortcut_problem(error: &anyhow::Error) -> String {
    match error.downcast_ref::<global_hotkey::Error>() {
        Some(global_hotkey::Error::AlreadyRegistered(_)) => {
            "Shortcut already in use. Choose another.".into()
        }
        Some(global_hotkey::Error::FailedToRegister(_)) => {
            "System rejected the shortcut. Choose another.".into()
        }
        _ => error.to_string(),
    }
}

impl Drop for Shortcut {
    fn drop(&mut self) {
        for ha in &self.ha {
            let _ = self.manager.unregister(ha.key);
        }
        for reg in &self.plugins {
            let _ = self.manager.unregister(reg.key);
        }
    }
}

fn native_id(key: HotKey) -> Result<u32> {
    #[cfg(windows)]
    {
        windows_shortcut::event_id(key).context("Unsupported Windows shortcut")
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        Ok(key.id())
    }
}

pub(super) fn apply_ha(
    shortcut: &mut Option<Shortcut>,
    path: &Path,
    bindings: &mut Vec<HaBinding>,
    index: Option<usize>,
    new: Option<HaBinding>,
) -> Result<()> {
    let old = index.and_then(|i| bindings.get(i).cloned());
    let mut updated = bindings.clone();
    match (index, new.clone()) {
        (None, Some(binding)) => updated.push(binding),
        (Some(i), Some(binding)) if i < updated.len() => updated[i] = binding,
        (Some(i), None) if i < updated.len() => {
            updated.remove(i);
        }
        (Some(_), _) => anyhow::bail!("Shortcut entry no longer exists"),
        (None, None) => anyhow::bail!("Cannot remove a missing shortcut entry"),
    }
    if let Some(manager) = shortcut.as_mut() {
        manager.replace_ha(old.as_ref(), new.clone())?;
    }
    if let Err(error) = shortcut_config::save_ha(path, &updated) {
        if let Some(manager) = shortcut.as_mut()
            && let Err(rollback) = manager.replace_ha(new.as_ref(), old)
        {
            log(
                path,
                &format!("Home Assistant shortcut rollback failed: {rollback:#}"),
            );
        }
        return Err(error).context("Could not persist Home Assistant shortcuts");
    }
    *bindings = updated;
    Ok(())
}
