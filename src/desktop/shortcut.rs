#[cfg(windows)]
use super::windows_shortcut::{self, Manager as GlobalHotKeyManager};
use crate::{logging::log, shortcut_config, shortcut_config::HaBinding};
use anyhow::{Context, Result};
use global_hotkey::{GlobalHotKeyEvent, hotkey::HotKey};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use global_hotkey::{GlobalHotKeyManager, HotKeyState};
use std::path::Path;

// One native registration manager on the UI thread. A failed replacement leaves
// the previous shortcut registered. No global keyboard hook is needed.
pub(super) struct Shortcut {
    manager: GlobalHotKeyManager,
    key: Option<HotKey>,
    pub(super) binding: String,
    ha: Vec<HaRegistration>,
    #[cfg(target_os = "macos")]
    held: bool,
}
struct HaRegistration {
    binding: HaBinding,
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
            key: None,
            binding: String::new(),
            ha: Vec::new(),
            #[cfg(target_os = "macos")]
            held: false,
        })
    }
    pub(super) fn change(&mut self, binding: &str) -> Result<()> {
        let next = if binding.is_empty() {
            None
        } else {
            Some(shortcut_config::parse_native(binding)?)
        };
        let next_id = next.map(native_id).transpose()?;
        if self.key.map(native_id).transpose()? == next_id {
            self.binding = binding.to_owned();
            return Ok(());
        }
        if let Some(id) = next_id {
            anyhow::ensure!(
                !self.ha.iter().any(|ha| native_id(ha.key).ok() == Some(id)),
                "Shortcut already assigned"
            );
        }
        // Register first, so a conflicting binding never removes the working one.
        if let Some(key) = next {
            self.manager
                .register(key)
                .context("Cannot register shortcut")?;
        }
        if let Some(old) = self.key
            && let Err(e) = self.manager.unregister(old)
        {
            if let Some(key) = next {
                let _ = self.manager.unregister(key);
            }
            return Err(e).context("Cannot unregister previous shortcut");
        }
        self.key = next;
        self.binding = binding.to_owned();
        #[cfg(target_os = "macos")]
        {
            self.held = false;
        }
        Ok(())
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
            self.key.is_none_or(|mic| native_id(mic).ok() != Some(id)),
            "Shortcut already assigned"
        );
        anyhow::ensure!(
            self.ha.iter().enumerate().all(|(index, registered)| {
                Some(index) == old_index || native_id(registered.key).ok() != Some(id)
            }),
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
    #[cfg(windows)]
    pub(super) fn pressed(&self, event: GlobalHotKeyEvent) -> bool {
        self.key.and_then(windows_shortcut::event_id) == Some(event.id)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn pressed(&self, event: GlobalHotKeyEvent) -> bool {
        self.key.map(|key| key.id()) == Some(event.id) && event.state == HotKeyState::Pressed
    }

    #[cfg(target_os = "macos")]
    pub(super) fn pressed(&mut self, event: GlobalHotKeyEvent) -> bool {
        if self.key.and_then(|key| native_id(key).ok()) != Some(event.id) {
            return false;
        }
        match event.state {
            HotKeyState::Pressed if !self.held => {
                self.held = true;
                true
            }
            HotKeyState::Pressed => false,
            HotKeyState::Released => {
                self.held = false;
                false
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
        if let Some(key) = self.key {
            let _ = self.manager.unregister(key);
        }
        for ha in &self.ha {
            let _ = self.manager.unregister(ha.key);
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
pub(super) fn apply_binding(
    shortcut: &mut Option<Shortcut>,
    path: &Path,
    binding: &str,
) -> Result<()> {
    if shortcut.is_none() {
        *shortcut = Some(Shortcut::new()?);
    }
    let h = shortcut.as_mut().expect("shortcut initialized");
    let old = h.binding.clone();
    h.change(binding)?;
    if let Err(e) = shortcut_config::save(path, binding) {
        if let Err(rollback) = h.change(&old) {
            log(path, &format!("Shortcut rollback failed: {rollback:#}"));
        }
        return Err(e).context("Could not persist shortcut");
    }
    Ok(())
}
