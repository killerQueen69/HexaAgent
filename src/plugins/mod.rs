//! External sidecar plugin discovery, manifest confinement, persistence, and lifecycle.
pub mod catalog;
pub mod protocol;
pub mod supervisor;

use crate::logging::log;
use anyhow::{Context, Result, ensure};
use protocol::{
    HostMessage, PROTOCOL_VERSION, PluginId, PluginMessage, PluginTrayItem, Tone, TrayIconState,
    UiDocument,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use supervisor::{PluginEvent, PluginProcess};

const PLUGINS_DIR: &str = "plugins";
const PLUGINS_PREFS_FILE: &str = "plugins.toml";
const MANIFEST_FILE: &str = "plugin.toml";

#[derive(Clone, Debug, Deserialize)]
pub struct PluginManifest {
    pub protocol: u32,
    pub id: PluginId,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub bin: String,
    #[serde(default = "default_true")]
    pub autostart: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginState {
    Stopped,
    Starting,
    Running,
    Crashed {
        code: Option<i32>,
        stderr: Vec<String>,
    },
}

#[derive(Clone, Debug)]
pub struct PluginSnapshot {
    pub id: PluginId,
    pub name: String,
    pub version: String,
    pub description: String,
    pub enabled: bool,
    pub ha_plugin_switch: bool,
    pub state: PluginState,
    pub badge: String,
    pub tone: Tone,
    pub detail: String,
    pub capabilities: Vec<String>,
    pub ui: Option<UiDocument>,
    pub tray_item: Option<PluginTrayItem>,
    pub tray_icon_state: Option<TrayIconState>,
}

impl PluginSnapshot {
    pub fn has_capability(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct PluginsPrefs {
    enabled: BTreeMap<String, bool>,
    ha_plugin_switch: BTreeMap<String, bool>,
}

struct PluginRecord {
    manifest: PluginManifest,
    dir: PathBuf,
    bin_path: PathBuf,
    data_dir: PathBuf,
    enabled: bool,
    ha_plugin_switch: bool,
    state: PluginState,
    badge: String,
    tone: Tone,
    detail: String,
    ui: Option<UiDocument>,
    tray_item: Option<PluginTrayItem>,
    tray_icon_state: Option<TrayIconState>,
    generation: u64,
    process: Option<PluginProcess>,
}

impl PluginRecord {
    fn snapshot(&self) -> PluginSnapshot {
        PluginSnapshot {
            id: self.manifest.id.clone(),
            name: self.manifest.name.clone(),
            version: self.manifest.version.clone(),
            description: self.manifest.description.clone(),
            enabled: self.enabled,
            ha_plugin_switch: self.ha_plugin_switch,
            state: self.state.clone(),
            badge: self.badge.clone(),
            tone: self.tone,
            detail: self.detail.clone(),
            capabilities: self.manifest.capabilities.clone(),
            ui: self.ui.clone(),
            tray_item: self.tray_item.clone(),
            tray_icon_state: self.tray_icon_state,
        }
    }
}

pub type EventCallback = Arc<dyn Fn(PluginId, PluginEvent) + Send + Sync>;

pub struct PluginManager {
    config_path: PathBuf,
    plugins_dir: PathBuf,
    prefs: PluginsPrefs,
    records: Vec<PluginRecord>,
    on_event: EventCallback,
}

impl PluginManager {
    pub fn new<F>(config_path: PathBuf, on_event: F) -> Self
    where
        F: Fn(PluginId, PluginEvent) + Send + Sync + 'static,
    {
        let plugins_dir = plugins_dir(&config_path);
        let prefs = load_prefs(&config_path).unwrap_or_else(|err| {
            log(
                &config_path,
                &format!("Could not read plugins.toml: {err:#}"),
            );
            PluginsPrefs::default()
        });
        Self {
            config_path,
            plugins_dir,
            prefs,
            records: Vec::new(),
            on_event: Arc::new(on_event),
        }
    }

    pub fn plugins_dir(&self) -> &Path {
        &self.plugins_dir
    }

    /// Scan `<config_dir>/plugins/<id>/plugin.toml`, keeping already-running plugins alive
    /// when still present and stopping any removed from disk.
    pub fn rescan(&mut self, autostart: bool) -> Vec<PluginId> {
        let discovered = discover_plugins(&self.plugins_dir, &self.config_path);
        let discovered_ids: BTreeSet<PluginId> =
            discovered.iter().map(|(m, _, _)| m.id.clone()).collect();

        let mut removed = Vec::new();
        let mut kept: BTreeMap<PluginId, PluginRecord> = BTreeMap::new();
        for mut rec in self.records.drain(..) {
            if discovered_ids.contains(&rec.manifest.id) {
                kept.insert(rec.manifest.id.clone(), rec);
            } else {
                if let Some(mut proc) = rec.process.take() {
                    proc.stop();
                }
                removed.push(rec.manifest.id);
            }
        }

        let mut next = Vec::with_capacity(discovered.len());
        for (manifest, dir, bin_path) in discovered {
            let enabled = self
                .prefs
                .enabled
                .get(manifest.id.as_str())
                .copied()
                .unwrap_or(manifest.autostart);
            let ha_plugin_switch = self
                .prefs
                .ha_plugin_switch
                .get(manifest.id.as_str())
                .copied()
                .unwrap_or(true);
            if let Some(mut existing) = kept.remove(&manifest.id) {
                existing.manifest = manifest;
                existing.dir = dir;
                existing.bin_path = bin_path;
                existing.enabled = enabled;
                existing.ha_plugin_switch = ha_plugin_switch;
                next.push(existing);
            } else {
                let data_dir = dir.join("data");
                next.push(PluginRecord {
                    manifest,
                    dir,
                    bin_path,
                    data_dir,
                    enabled,
                    ha_plugin_switch,
                    state: PluginState::Stopped,
                    badge: "Stopped".into(),
                    tone: Tone::Neutral,
                    detail: String::new(),
                    ui: None,
                    tray_item: None,
                    tray_icon_state: None,
                    generation: 0,
                    process: None,
                });
            }
        }
        next.sort_by(|a, b| a.manifest.name.cmp(&b.manifest.name));
        self.records = next;

        if autostart {
            for idx in 0..self.records.len() {
                if self.records[idx].enabled && self.records[idx].process.is_none() {
                    self.start_index(idx);
                }
            }
        }
        removed
    }

    pub fn snapshots(&self) -> Vec<PluginSnapshot> {
        self.records.iter().map(PluginRecord::snapshot).collect()
    }

    pub fn has_capability(&self, id: &PluginId, cap: &str) -> bool {
        self.records
            .iter()
            .find(|r| &r.manifest.id == id)
            .is_some_and(|r| r.manifest.capabilities.iter().any(|c| c == cap))
    }

    pub fn running_ids_with_capability(&self, cap: &str) -> Vec<PluginId> {
        self.records
            .iter()
            .filter(|r| r.process.is_some() && r.manifest.capabilities.iter().any(|c| c == cap))
            .map(|r| r.manifest.id.clone())
            .collect()
    }

    pub fn plugin_id_at(&self, index: usize) -> Option<PluginId> {
        self.records.get(index).map(|r| r.manifest.id.clone())
    }

    pub fn set_enabled(&mut self, index: usize, enabled: bool) -> Result<Option<PluginId>> {
        let Some(rec) = self.records.get_mut(index) else {
            return Ok(None);
        };
        let id = rec.manifest.id.clone();
        rec.enabled = enabled;
        self.prefs.enabled.insert(id.as_str().to_owned(), enabled);
        save_prefs(&self.config_path, &self.prefs)?;
        if enabled {
            self.start_index(index);
            Ok(None)
        } else {
            self.stop_index(index);
            Ok(Some(id))
        }
    }

    pub fn set_enabled_by_id(&mut self, id: &PluginId, enabled: bool) -> Result<Option<PluginId>> {
        let Some(idx) = self.records.iter().position(|r| &r.manifest.id == id) else {
            return Ok(None);
        };
        self.set_enabled(idx, enabled)
    }

    pub fn set_ha_plugin_switch(&mut self, id: &PluginId, expose: bool) -> Result<bool> {
        let Some(rec) = self.records.iter_mut().find(|r| &r.manifest.id == id) else {
            return Ok(false);
        };
        if rec.ha_plugin_switch == expose {
            return Ok(false);
        }
        rec.ha_plugin_switch = expose;
        self.prefs
            .ha_plugin_switch
            .insert(id.as_str().to_owned(), expose);
        save_prefs(&self.config_path, &self.prefs)?;
        Ok(true)
    }

    pub fn restart(&mut self, index: usize) {
        self.stop_index(index);
        if self.records.get(index).is_some_and(|r| r.enabled) {
            self.start_index(index);
        }
    }

    pub fn stop_by_id(&mut self, id: &PluginId) {
        if let Some(idx) = self.records.iter().position(|r| &r.manifest.id == id) {
            self.stop_index(idx);
        }
    }

    pub fn uninstall(&mut self, index: usize) -> Result<PluginId> {
        ensure!(index < self.records.len(), "Plugin is unavailable");
        self.stop_index(index);
        let rec = self.records.remove(index);
        let id = rec.manifest.id;
        self.prefs.enabled.remove(id.as_str());
        self.prefs.ha_plugin_switch.remove(id.as_str());
        let _ = save_prefs(&self.config_path, &self.prefs);
        catalog::uninstall_plugin(&self.plugins_dir, &id)?;
        Ok(id)
    }

    #[cfg(has_ui_probe)]
    pub fn pid_of(&self, id: &PluginId) -> Option<u32> {
        self.records
            .iter()
            .find(|r| &r.manifest.id == id)
            .and_then(|r| r.process.as_ref())
            .and_then(PluginProcess::pid)
    }

    pub fn send(&self, id: &PluginId, msg: &HostMessage) -> Result<()> {
        let rec = self
            .records
            .iter()
            .find(|r| &r.manifest.id == id)
            .with_context(|| format!("Unknown plugin '{id}'"))?;
        let proc = rec
            .process
            .as_ref()
            .with_context(|| format!("Plugin '{id}' is not running"))?;
        proc.send(msg)
    }

    pub fn is_current_generation(&self, id: &PluginId, event: &PluginEvent) -> bool {
        let Some(rec) = self.records.iter().find(|r| &r.manifest.id == id) else {
            return false;
        };
        let gen_id = match event {
            PluginEvent::Message(g, _) | PluginEvent::Exited { generation: g, .. } => *g,
        };
        gen_id == rec.generation
    }

    pub fn handle_event(&mut self, id: &PluginId, event: PluginEvent) -> Option<PluginMessage> {
        let rec = self.records.iter_mut().find(|r| &r.manifest.id == id)?;
        match event {
            PluginEvent::Message(gen_id, msg) => {
                if gen_id != rec.generation {
                    return None;
                }
                match &msg {
                    PluginMessage::Ready { protocol, status } => {
                        if *protocol != PROTOCOL_VERSION {
                            log(
                                &self.config_path,
                                &format!(
                                    "plugin[{id}] unsupported protocol {protocol} (expected {PROTOCOL_VERSION})"
                                ),
                            );
                        }
                        rec.state = PluginState::Running;
                        rec.badge = "Running".into();
                        rec.tone = Tone::Ok;
                        if !status.is_empty() {
                            rec.detail = status.clone();
                        }
                    }
                    PluginMessage::Status {
                        badge,
                        tone,
                        detail,
                    } => {
                        rec.state = PluginState::Running;
                        rec.badge = badge.clone();
                        rec.tone = *tone;
                        rec.detail = detail.clone();
                    }
                    PluginMessage::Ui { doc } => {
                        rec.ui = Some(doc.clone());
                    }
                    PluginMessage::Tray { item, icon_state }
                        if rec.manifest.capabilities.iter().any(|c| c == "tray") =>
                    {
                        rec.tray_item = item.clone();
                        rec.tray_icon_state = *icon_state;
                    }
                    _ => {}
                }
                Some(msg)
            }
            PluginEvent::Exited {
                generation,
                code,
                last_stderr,
            } => {
                // Ignore stale exit notification from a stopped or previous-generation process.
                if generation != rec.generation {
                    return None;
                }
                rec.process.as_ref()?;
                rec.process = None;
                rec.tray_item = None;
                rec.tray_icon_state = None;
                if rec.enabled {
                    let tail = last_stderr.last().cloned().unwrap_or_default();
                    rec.state = PluginState::Crashed {
                        code,
                        stderr: last_stderr,
                    };
                    rec.badge = "Crashed".into();
                    rec.tone = Tone::Error;
                    rec.detail = if !tail.is_empty() {
                        tail
                    } else if let Some(c) = code {
                        format!("Exited with status {c}")
                    } else {
                        "Process exited unexpectedly".into()
                    };
                } else {
                    rec.state = PluginState::Stopped;
                    rec.badge = "Stopped".into();
                    rec.tone = Tone::Neutral;
                    rec.detail.clear();
                }
                None
            }
        }
    }

    pub fn stop_all(&mut self) {
        for idx in 0..self.records.len() {
            self.stop_index(idx);
        }
    }

    fn start_index(&mut self, index: usize) {
        let Some(rec) = self.records.get_mut(index) else {
            return;
        };
        if rec.process.is_some() {
            return;
        }
        rec.generation = rec.generation.wrapping_add(1);
        let generation = rec.generation;
        rec.state = PluginState::Starting;
        rec.badge = "Starting".into();
        rec.tone = Tone::Accent;
        rec.detail.clear();
        rec.tray_item = None;
        rec.tray_icon_state = None;
        let cb = Arc::clone(&self.on_event);
        match PluginProcess::spawn(
            rec.manifest.id.clone(),
            generation,
            &rec.bin_path,
            &rec.dir,
            &rec.data_dir,
            self.config_path.clone(),
            move |id, ev| cb(id, ev),
        ) {
            Ok(proc) => rec.process = Some(proc),
            Err(err) => {
                log(
                    &self.config_path,
                    &format!("Could not start plugin '{}': {err:#}", rec.manifest.id),
                );
                rec.state = PluginState::Crashed {
                    code: None,
                    stderr: vec![format!("{err:#}")],
                };
                rec.badge = "Failed".into();
                rec.tone = Tone::Error;
                rec.detail = format!("{err}");
            }
        }
    }

    fn stop_index(&mut self, index: usize) {
        let Some(rec) = self.records.get_mut(index) else {
            return;
        };
        rec.generation = rec.generation.wrapping_add(1);
        if let Some(mut proc) = rec.process.take() {
            proc.stop();
        }
        rec.state = PluginState::Stopped;
        rec.badge = "Stopped".into();
        rec.tone = Tone::Neutral;
        rec.detail.clear();
        rec.tray_item = None;
        rec.tray_icon_state = None;
    }
}

impl Drop for PluginManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

pub fn plugins_dir(config_path: &Path) -> PathBuf {
    config_path.with_file_name(PLUGINS_DIR)
}

fn load_prefs(config_path: &Path) -> Result<PluginsPrefs> {
    let path = config_path.with_file_name(PLUGINS_PREFS_FILE);
    match fs::read_to_string(&path) {
        Ok(raw) => Ok(toml::from_str(&raw)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(PluginsPrefs::default()),
        Err(err) => Err(err.into()),
    }
}

fn save_prefs(config_path: &Path, prefs: &PluginsPrefs) -> Result<()> {
    let path = config_path.with_file_name(PLUGINS_PREFS_FILE);
    let raw = toml::to_string(prefs)?;
    crate::atomic_file::replace(&path, raw.as_bytes())?;
    Ok(())
}

/// Validate manifest and resolve confined binary path inside `dir`.
pub fn load_manifest_in_dir(dir: &Path) -> Result<(PluginManifest, PathBuf)> {
    let dir_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid plugin directory name")?;
    let expected_id = PluginId::parse(dir_name)?;
    let raw = fs::read_to_string(dir.join(MANIFEST_FILE))?;
    let manifest: PluginManifest = toml::from_str(&raw)?;
    ensure!(
        manifest.protocol == PROTOCOL_VERSION,
        "Unsupported plugin protocol {}",
        manifest.protocol
    );
    ensure!(
        manifest.id == expected_id,
        "Manifest id '{}' does not match directory '{}'",
        manifest.id,
        expected_id
    );
    ensure!(!manifest.name.trim().is_empty(), "Manifest name is empty");

    let bin_path = resolve_confined_bin(dir, &manifest.bin)?;
    Ok((manifest, bin_path))
}

/// Confines `bin` strictly inside `dir` (rejects `..`, absolute paths, and escaping symlinks).
pub fn resolve_confined_bin(dir: &Path, bin: &str) -> Result<PathBuf> {
    let trimmed = bin.trim();
    ensure!(!trimmed.is_empty(), "Manifest bin is empty");
    let rel = Path::new(trimmed);
    ensure!(!rel.is_absolute(), "Plugin bin must be a relative path");
    for comp in rel.components() {
        ensure!(
            matches!(comp, std::path::Component::Normal(_)),
            "Plugin bin contains disallowed path component"
        );
    }

    let candidate = {
        let base = dir.join(rel);
        #[cfg(windows)]
        {
            if base.extension().is_none() {
                let with_exe = base.with_extension("exe");
                if with_exe.exists() { with_exe } else { base }
            } else {
                base
            }
        }
        #[cfg(not(windows))]
        base
    };

    let canon_dir = fs::canonicalize(dir)
        .with_context(|| format!("Could not canonicalize plugin dir {}", dir.display()))?;
    let canon_bin = fs::canonicalize(&candidate)
        .with_context(|| format!("Plugin binary missing: {}", candidate.display()))?;
    ensure!(
        canon_bin.starts_with(&canon_dir) && canon_bin != canon_dir,
        "Plugin binary escapes plugin directory"
    );
    ensure!(canon_bin.is_file(), "Plugin binary is not a regular file");
    Ok(canon_bin)
}

fn discover_plugins(root: &Path, log_path: &Path) -> Vec<(PluginManifest, PathBuf, PathBuf)> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() || !dir.join(MANIFEST_FILE).is_file() {
            continue;
        }
        match load_manifest_in_dir(&dir) {
            Ok((manifest, bin)) => out.push((manifest, dir, bin)),
            Err(err) => {
                log(
                    log_path,
                    &format!("Skipping invalid plugin {}: {err:#}", dir.display()),
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hexa-plugin-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn manifest_rejects_traversal_and_id_mismatch() {
        let root = temp_dir("manifest");
        let pdir = root.join("demo");
        fs::create_dir_all(&pdir).unwrap();
        fs::write(pdir.join("bin"), b"x").unwrap();

        // Traversal bin
        fs::write(
            pdir.join("plugin.toml"),
            "protocol = 1\nid = \"demo\"\nname = \"Demo\"\nbin = \"../escape\"\n",
        )
        .unwrap();
        assert!(load_manifest_in_dir(&pdir).is_err());

        // Mismatched id
        fs::write(
            pdir.join("plugin.toml"),
            "protocol = 1\nid = \"other\"\nname = \"Demo\"\nbin = \"bin\"\n",
        )
        .unwrap();
        assert!(load_manifest_in_dir(&pdir).is_err());

        // Valid
        fs::write(
            pdir.join("plugin.toml"),
            "protocol = 1\nid = \"demo\"\nname = \"Demo\"\nbin = \"bin\"\n",
        )
        .unwrap();
        assert!(load_manifest_in_dir(&pdir).is_ok());

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn manifest_rejects_escaping_symlink() {
        use std::os::unix::fs::symlink;
        let root = temp_dir("symlink");
        let outside = root.join("outside-bin");
        fs::write(&outside, b"x").unwrap();
        let pdir = root.join("demo");
        fs::create_dir_all(&pdir).unwrap();
        symlink(&outside, pdir.join("link-bin")).unwrap();
        fs::write(
            pdir.join("plugin.toml"),
            "protocol = 1\nid = \"demo\"\nname = \"Demo\"\nbin = \"link-bin\"\n",
        )
        .unwrap();
        assert!(load_manifest_in_dir(&pdir).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn supervisor_smoke_ready_ui_shutdown_and_crash() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;
        use std::time::Duration;

        let root = temp_dir("smoke");
        let cfg = root.join("config.toml");
        let pdir = root.join("plugins").join("echo");
        fs::create_dir_all(&pdir).unwrap();
        let script = pdir.join("echo.sh");
        fs::write(
            &script,
            "#!/bin/sh\nread line\necho '{\"type\":\"ready\",\"protocol\":1,\"status\":\"OK\"}'\necho '{\"type\":\"ui\",\"doc\":{\"title\":\"Echo\",\"nodes\":[]}}'\nwhile read line; do\n  case \"$line\" in\n    *shutdown*) exit 0 ;;\n    *crash*) echo 'boom' >&2; exit 7 ;;\n  esac\ndone\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            pdir.join("plugin.toml"),
            "protocol = 1\nid = \"echo\"\nname = \"Echo\"\nbin = \"echo.sh\"\nautostart = true\n",
        )
        .unwrap();

        let (tx, rx) = mpsc::channel();
        let mut mgr = PluginManager::new(cfg, move |id, ev| {
            let _ = tx.send((id, ev));
        });
        mgr.rescan(true);

        let mut got_ready = false;
        let mut got_ui = false;
        for _ in 0..4 {
            if let Ok((id, ev)) = rx.recv_timeout(Duration::from_secs(2)) {
                if let Some(msg) = mgr.handle_event(&id, ev) {
                    match msg {
                        PluginMessage::Ready { .. } => got_ready = true,
                        PluginMessage::Ui { .. } => got_ui = true,
                        _ => {}
                    }
                }
                if got_ready && got_ui {
                    break;
                }
            }
        }
        assert!(got_ready && got_ui);
        assert_eq!(mgr.snapshots()[0].state, PluginState::Running);

        // Trigger crash
        let pid = PluginId::parse("echo").unwrap();
        mgr.send(&pid, &HostMessage::Action { id: "crash".into() })
            .unwrap();
        let mut crashed = false;
        for _ in 0..4 {
            if let Ok((id, ev)) = rx.recv_timeout(Duration::from_secs(2)) {
                mgr.handle_event(&id, ev);
                if matches!(mgr.snapshots()[0].state, PluginState::Crashed { .. }) {
                    crashed = true;
                    break;
                }
            }
        }
        assert!(crashed);

        // Restart must ignore stale Exited events from the previous process generation.
        mgr.restart(0);
        mgr.handle_event(
            &pid,
            PluginEvent::Exited {
                generation: 1,
                code: Some(0),
                last_stderr: Vec::new(),
            },
        );
        let mut restarted_ok = false;
        for _ in 0..4 {
            if let Ok((id, ev)) = rx.recv_timeout(Duration::from_secs(2))
                && let Some(PluginMessage::Ready { .. }) = mgr.handle_event(&id, ev)
            {
                restarted_ok = true;
                break;
            }
        }
        assert!(restarted_ok);
        assert_eq!(mgr.snapshots()[0].state, PluginState::Running);
        mgr.stop_all();
        assert_eq!(mgr.snapshots()[0].state, PluginState::Stopped);

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn tray_item_respects_capability_and_clears_on_stop_and_exit() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;
        use std::time::Duration;

        let root = temp_dir("tray-cap");
        let cfg = root.join("config.toml");
        let pdir = root.join("plugins").join("traydemo");
        fs::create_dir_all(&pdir).unwrap();
        let script = pdir.join("traydemo.sh");
        fs::write(
            &script,
            "#!/bin/sh\nread line\necho '{\"type\":\"ready\",\"protocol\":1,\"status\":\"OK\"}'\necho '{\"type\":\"tray\",\"item\":{\"label\":\"Demo: Running\",\"enabled\":true,\"action_id\":\"pause\"}}'\nwhile read line; do\n  case \"$line\" in\n    *shutdown*) exit 0 ;;\n  esac\ndone\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            pdir.join("plugin.toml"),
            "protocol = 1\nid = \"traydemo\"\nname = \"TrayDemo\"\nbin = \"traydemo.sh\"\nautostart = true\ncapabilities = [\"tray\"]\n",
        )
        .unwrap();

        let (tx, rx) = mpsc::channel();
        let mut mgr = PluginManager::new(cfg, move |id, ev| {
            let _ = tx.send((id, ev));
        });
        mgr.rescan(true);

        let mut got_tray = false;
        for _ in 0..4 {
            if let Ok((id, ev)) = rx.recv_timeout(Duration::from_secs(2))
                && let Some(PluginMessage::Tray { .. }) = mgr.handle_event(&id, ev)
            {
                got_tray = true;
                break;
            }
        }
        assert!(got_tray);
        assert_eq!(
            mgr.snapshots()[0]
                .tray_item
                .as_ref()
                .map(|t| t.label.as_str()),
            Some("Demo: Running")
        );

        mgr.stop_all();
        assert!(mgr.snapshots()[0].tray_item.is_none());

        let _ = fs::remove_dir_all(root);
    }
}
