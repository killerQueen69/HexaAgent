//! Cross-platform native widget state store, live entity catalog, and Home Assistant bridge.

#[cfg_attr(not(windows), allow(dead_code))]
pub mod adaptive_card;
pub mod bridge;
pub mod cli;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;

use crate::{
    home_assistant::{
        self, Action as HaAction, Entity as HaEntity, EntityStateUpdate, HaStatus,
        Settings as HaSettings,
    },
    logging::log,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const MAX_WATCHED_ENTITIES: usize = 64;
const CATALOG_TTL: Duration = Duration::from_secs(30);
const RELOAD_MIN_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidgetKind {
    Button,
    Switch,
    Sensor,
}

impl WidgetKind {
    pub fn for_domain(domain: &str) -> Option<(Self, HaAction)> {
        match domain {
            "switch" | "light" | "input_boolean" => Some((Self::Switch, HaAction::Toggle)),
            "button" => Some((Self::Button, HaAction::Press)),
            "scene" => Some((Self::Button, HaAction::Activate)),
            "script" => Some((Self::Button, HaAction::Run)),
            "automation" => Some((Self::Button, HaAction::Trigger)),
            "sensor" | "binary_sensor" => Some((Self::Sensor, HaAction::Read)),
            _ => None,
        }
    }

    pub fn from_query(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "button" => Some(Self::Button),
            "switch" => Some(Self::Switch),
            "sensor" => Some(Self::Sensor),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Button => "Button",
            Self::Switch => "Switch",
            Self::Sensor => "Sensor",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecuteAction {
    Trigger,
    Toggle,
    On,
    Off,
    Refresh,
}

pub fn validate_widget_entity_id(entity_id: &str) -> Result<(&str, WidgetKind, HaAction)> {
    let (domain, object) = entity_id
        .split_once('.')
        .ok_or_else(|| anyhow!("Invalid entity ID '{entity_id}'"))?;
    let valid_part = |part: &str| {
        !part.is_empty()
            && part.len() <= 128
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    ensure!(
        valid_part(domain) && valid_part(object) && !object.contains('.'),
        "Invalid entity ID '{entity_id}'"
    );
    let (kind, default_action) = WidgetKind::for_domain(domain)
        .ok_or_else(|| anyhow!("Entity domain '{domain}' is not supported by widgets"))?;
    Ok((domain, kind, default_action))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetState {
    pub id: String,
    pub entity_id: String,
    pub label: String,
    pub kind: WidgetKind,
    pub icon: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub display_value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_on: Option<bool>,
    pub available: bool,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetSnapshot {
    pub version: u64,
    pub ha_status: String,
    pub updated_at: u64,
    pub items: Vec<WidgetState>,
}

pub fn widgets_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("widgets")
}

pub fn state_file(config_path: &Path) -> PathBuf {
    widgets_dir(config_path).join("state.json")
}

pub fn bridge_file(config_path: &Path) -> PathBuf {
    widgets_dir(config_path).join("bridge.json")
}

pub fn watched_file(config_path: &Path) -> PathBuf {
    widgets_dir(config_path).join("watched.json")
}

pub fn cleanup_runtime_files(config_path: &Path) {
    let _ = fs::remove_file(bridge_file(config_path));
    let _ = fs::remove_file(state_file(config_path));
    let _ = fs::remove_file(watched_file(config_path));
    let _ = fs::remove_dir(widgets_dir(config_path));
}

pub fn ensure_widgets_dir(config_path: &Path) -> Result<PathBuf> {
    let dir = widgets_dir(config_path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("Create widgets directory {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(&dir)
            .with_context(|| format!("Create widgets directory {}", dir.display()))?;
    }
    Ok(dir)
}

fn load_watched_entities(config_path: &Path) -> Vec<String> {
    let Ok(bytes) = fs::read(watched_file(config_path)) else {
        return Vec::new();
    };
    let Ok(raw) = serde_json::from_slice::<Vec<String>>(&bytes) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for id in raw {
        if validate_widget_entity_id(&id).is_ok() && !out.contains(&id) {
            out.push(id);
            if out.len() >= MAX_WATCHED_ENTITIES {
                break;
            }
        }
    }
    out
}

fn persist_watched_entities(config_path: &Path, watched: &[String]) {
    if ensure_widgets_dir(config_path).is_err() {
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(watched) {
        let _ = crate::atomic_file::replace(&watched_file(config_path), &bytes);
    }
}

pub fn ha_status_key(status: HaStatus) -> &'static str {
    match status {
        HaStatus::NotConfigured => "not_configured",
        HaStatus::Connecting => "connecting",
        HaStatus::Connected => "connected",
        HaStatus::Offline => "offline",
        HaStatus::AuthenticationFailed => "auth_error",
    }
}

pub fn default_icon_for(domain: &str, device_class: Option<&str>) -> &'static str {
    if let Some(dc) = device_class {
        match dc {
            "temperature" => return "thermometer",
            "humidity" | "moisture" => return "droplet",
            "battery" => return "battery",
            "door" | "garage_door" | "opening" => return "door",
            "window" => return "window",
            "motion" | "occupancy" | "presence" => return "motion",
            "power" | "energy" | "current" | "voltage" => return "bolt",
            "lock" => return "lock",
            "plug" | "outlet" => return "plug",
            "light" | "illuminance" => return "light",
            "connectivity" | "signal_strength" => return "wifi",
            _ => {}
        }
    }
    match domain {
        "light" => "light",
        "switch" | "input_boolean" => "switch",
        "button" => "button",
        "scene" => "scene",
        "script" => "script",
        "automation" => "automation",
        "binary_sensor" => "sensor_binary",
        _ => "sensor",
    }
}

pub fn format_display_value(
    kind: WidgetKind,
    domain: &str,
    device_class: Option<&str>,
    state: &str,
    unit: Option<&str>,
) -> (String, Option<bool>, bool) {
    let trimmed = state.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("unavailable")
        || trimmed.eq_ignore_ascii_case("unknown")
    {
        let label = match kind {
            WidgetKind::Button => "Ready".into(),
            _ if trimmed.eq_ignore_ascii_case("unavailable") => "Unavailable".into(),
            _ => "—".into(),
        };
        let available =
            matches!(kind, WidgetKind::Button) && !trimmed.eq_ignore_ascii_case("unavailable");
        return (label, None, available);
    }

    match kind {
        WidgetKind::Switch => {
            let is_on = trimmed.eq_ignore_ascii_case("on");
            let text = if is_on { "On" } else { "Off" };
            (text.into(), Some(is_on), true)
        }
        WidgetKind::Button => ("Ready".into(), None, true),
        WidgetKind::Sensor => {
            if domain == "binary_sensor" {
                let is_on = trimmed.eq_ignore_ascii_case("on");
                let text = match (device_class, is_on) {
                    (Some("door" | "window" | "garage_door" | "opening"), true) => "Open",
                    (Some("door" | "window" | "garage_door" | "opening"), false) => "Closed",
                    (Some("motion" | "occupancy" | "presence"), true) => "Detected",
                    (Some("motion" | "occupancy" | "presence"), false) => "Clear",
                    (Some("lock"), true) => "Unlocked",
                    (Some("lock"), false) => "Locked",
                    (Some("connectivity"), true) => "Connected",
                    (Some("connectivity"), false) => "Disconnected",
                    (Some("plug" | "power"), true) => "On",
                    (Some("plug" | "power"), false) => "Off",
                    (_, true) => "On",
                    (_, false) => "Off",
                };
                return (text.into(), Some(is_on), true);
            }
            let display = match unit {
                Some(u) if !u.is_empty() => format!("{trimmed} {u}"),
                _ => trimmed.to_owned(),
            };
            (display, None, true)
        }
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedEntity {
    state: String,
    unit: Option<String>,
    friendly_name: Option<String>,
    device_class: Option<String>,
    updated_at: u64,
}

#[derive(Clone, Debug)]
struct CatalogEntry {
    entity_id: String,
    label: String,
    kind: WidgetKind,
    domain: String,
    state: String,
    unit: Option<String>,
    device_class: Option<String>,
    updated_at: u64,
}

type WatchCallback = Arc<dyn Fn() + Send + Sync>;

struct StoreInner {
    enabled: bool,
    watched: Vec<String>,
    states: HashMap<String, CachedEntity>,
    catalog: Option<(Instant, Vec<CatalogEntry>)>,
    ha_status: HaStatus,
    snapshot: WidgetSnapshot,
    last_reload: Option<Instant>,
    shutdown: bool,
}

/// Thread-safe live widget state store shared between `Agent`, the loopback HTTP
/// bridge, and OS-native widget providers.
pub struct WidgetStore {
    config_path: PathBuf,
    ha_settings: RwLock<HaSettings>,
    on_watch_changed: Option<WatchCallback>,
    inner: Mutex<StoreInner>,
    changed: Condvar,
}

impl WidgetStore {
    pub fn new(
        config_path: PathBuf,
        ha: HaSettings,
        enabled: bool,
        on_watch_changed: Option<WatchCallback>,
    ) -> Arc<Self> {
        let watched = if enabled {
            load_watched_entities(&config_path)
        } else {
            Vec::new()
        };
        let inner = StoreInner {
            enabled,
            watched,
            states: HashMap::new(),
            catalog: None,
            ha_status: if ha.configured() {
                HaStatus::Connecting
            } else {
                HaStatus::NotConfigured
            },
            snapshot: WidgetSnapshot::default(),
            last_reload: None,
            shutdown: !enabled,
        };
        let store = Arc::new(Self {
            config_path,
            ha_settings: RwLock::new(ha),
            on_watch_changed,
            inner: Mutex::new(inner),
            changed: Condvar::new(),
        });
        store.rebuild_and_persist(false, false);
        store
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn set_enabled(&self, enabled: bool) {
        let changed = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            if guard.enabled == enabled {
                false
            } else {
                guard.enabled = enabled;
                guard.shutdown = !enabled;
                if !enabled {
                    guard.watched.clear();
                    guard.watched.shrink_to_fit();
                    guard.states.clear();
                    guard.states.shrink_to_fit();
                    guard.catalog = None;
                }
                true
            }
        };
        if changed {
            self.rebuild_and_persist(true, true);
        }
    }

    pub fn watched_entity_ids(&self) -> Vec<String> {
        let Ok(guard) = self.inner.lock() else {
            return Vec::new();
        };
        if !guard.enabled {
            return Vec::new();
        }
        guard.watched.clone()
    }

    pub fn set_ha_settings(&self, settings: HaSettings) {
        if let Ok(mut guard) = self.ha_settings.write() {
            *guard = settings;
        }
        if let Ok(mut guard) = self.inner.lock() {
            guard.catalog = None;
        }
    }

    pub fn set_ha_status(&self, status: HaStatus) {
        let changed = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            if guard.ha_status == status {
                false
            } else {
                guard.ha_status = status;
                true
            }
        };
        if changed {
            self.rebuild_and_persist(true, true);
        }
    }

    /// Registers an entity ID into the active watched set (persisted in `widgets/watched.json`)
    /// so `HaWatch` subscribes to live WebSocket deltas for it.
    pub fn watch_entity(&self, entity_id: &str) -> Result<bool> {
        validate_widget_entity_id(entity_id)?;
        let (added, to_persist) = {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| anyhow!("Widget store lock poisoned"))?;
            if !guard.enabled {
                return Ok(false);
            }
            if guard.watched.iter().any(|id| id == entity_id) {
                (false, None)
            } else {
                if guard.watched.len() >= MAX_WATCHED_ENTITIES {
                    guard.watched.remove(0);
                }
                guard.watched.push(entity_id.to_owned());
                (true, Some(guard.watched.clone()))
            }
        };
        if let Some(watched) = to_persist {
            persist_watched_entities(&self.config_path, &watched);
            self.rebuild_and_persist(false, false);
            if let Some(cb) = &self.on_watch_changed {
                cb();
            }
        }
        Ok(added)
    }

    /// Lists all widget-capable Home Assistant entities (for native widget pickers).
    pub fn list_entities(&self, kind_filter: Option<WidgetKind>) -> WidgetSnapshot {
        let (enabled, ha_status, cached_catalog) = {
            let Ok(guard) = self.inner.lock() else {
                return WidgetSnapshot::default();
            };
            if !guard.enabled {
                return WidgetSnapshot {
                    version: guard.snapshot.version,
                    ha_status: "disabled".into(),
                    updated_at: unix_now_secs(),
                    items: Vec::new(),
                };
            }
            let fresh = guard
                .catalog
                .as_ref()
                .filter(|(fetched, _)| fetched.elapsed() < CATALOG_TTL)
                .map(|(_, entries)| entries.clone());
            (guard.enabled, guard.ha_status, fresh)
        };
        if !enabled {
            return WidgetSnapshot::default();
        }

        let catalog = match cached_catalog {
            Some(entries) => entries,
            None => {
                let settings = self.ha_settings.read().ok().map(|s| s.clone());
                let fetched = settings
                    .filter(HaSettings::configured)
                    .and_then(|s| home_assistant::entities(&s).ok());
                if let Some(entities) = fetched {
                    let now = unix_now_secs();
                    let entries = build_catalog_entries(entities, now);
                    if let Ok(mut guard) = self.inner.lock() {
                        guard.catalog = Some((Instant::now(), entries.clone()));
                    }
                    entries
                } else {
                    self.inner
                        .lock()
                        .ok()
                        .and_then(|g| g.catalog.as_ref().map(|(_, e)| e.clone()))
                        .unwrap_or_default()
                }
            }
        };

        let Ok(guard) = self.inner.lock() else {
            return WidgetSnapshot::default();
        };
        let now = unix_now_secs();
        let ha_connected = guard.ha_status == HaStatus::Connected;
        let items: Vec<WidgetState> = catalog
            .into_iter()
            .filter(|e| kind_filter.is_none_or(|k| k == e.kind))
            .map(|e| {
                let live = guard.states.get(&e.entity_id);
                let raw_state = live.map_or(e.state.as_str(), |c| c.state.as_str());
                let unit = live.and_then(|c| c.unit.clone()).or_else(|| e.unit.clone());
                let device_class = live
                    .and_then(|c| c.device_class.as_deref())
                    .or(e.device_class.as_deref());
                let label = live
                    .and_then(|c| c.friendly_name.as_deref())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(e.label.as_str())
                    .to_owned();
                let (display_value, is_on, available) = format_display_value(
                    e.kind,
                    &e.domain,
                    device_class,
                    raw_state,
                    unit.as_deref(),
                );
                let icon = default_icon_for(&e.domain, device_class).to_owned();
                WidgetState {
                    id: e.entity_id.clone(),
                    entity_id: e.entity_id,
                    label,
                    kind: e.kind,
                    icon,
                    state: raw_state.to_owned(),
                    unit,
                    display_value,
                    is_on,
                    available: available
                        && (ha_connected || live.is_some() || !raw_state.is_empty()),
                    updated_at: live.map_or(e.updated_at, |c| c.updated_at),
                }
            })
            .collect();

        WidgetSnapshot {
            version: guard.snapshot.version,
            ha_status: ha_status_key(ha_status).into(),
            updated_at: now,
            items,
        }
    }

    /// Returns the live state for a single Home Assistant entity and registers it for
    /// real-time WebSocket updates if not already watched.
    pub fn entity_state(&self, entity_id: &str) -> Result<WidgetState> {
        let (domain, kind, _) = validate_widget_entity_id(entity_id)?;
        let domain = domain.to_owned();
        let _ = self.watch_entity(entity_id)?;

        let has_cached = self
            .inner
            .lock()
            .ok()
            .is_some_and(|g| g.states.contains_key(entity_id));

        if !has_cached {
            let settings = self
                .ha_settings
                .read()
                .map_err(|_| anyhow!("HA settings lock poisoned"))?
                .clone();
            if settings.configured()
                && let Ok(entity) = home_assistant::entity_state(&settings, entity_id)
            {
                self.apply_entity_response(&entity, false);
            }
        }

        let guard = self
            .inner
            .lock()
            .map_err(|_| anyhow!("Widget store lock poisoned"))?;
        Ok(build_widget_state(
            entity_id,
            &domain,
            kind,
            guard.states.get(entity_id),
            catalog_label_for(&guard.catalog, entity_id),
            guard.ha_status == HaStatus::Connected,
            unix_now_secs(),
        ))
    }

    pub fn apply_updates(&self, updates: &[EntityStateUpdate]) {
        if updates.is_empty() {
            return;
        }
        let mut any_changed = false;
        let mut urgent = false;
        {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            if !guard.enabled {
                return;
            }
            for update in updates {
                let prev = guard.states.get(&update.entity_id);
                let friendly_name = update
                    .friendly_name
                    .clone()
                    .or_else(|| prev.and_then(|p| p.friendly_name.clone()));
                let unit = update
                    .unit
                    .clone()
                    .or_else(|| prev.and_then(|p| p.unit.clone()));
                let device_class = update
                    .device_class
                    .clone()
                    .or_else(|| prev.and_then(|p| p.device_class.clone()));
                let next = CachedEntity {
                    state: update.state.clone(),
                    unit,
                    friendly_name,
                    device_class,
                    updated_at: update.updated_at,
                };
                let visual_changed = prev.is_none_or(|p| {
                    p.state != next.state
                        || p.unit != next.unit
                        || p.device_class != next.device_class
                        || p.friendly_name != next.friendly_name
                });
                if visual_changed {
                    any_changed = true;
                    if let Ok((_, WidgetKind::Switch, _)) =
                        validate_widget_entity_id(&update.entity_id)
                    {
                        urgent = true;
                    }
                }
                guard.states.insert(update.entity_id.clone(), next);
            }
        }
        if any_changed {
            self.rebuild_and_persist(urgent, true);
        }
    }

    pub fn snapshot(&self) -> WidgetSnapshot {
        self.inner
            .lock()
            .map(|g| g.snapshot.clone())
            .unwrap_or_default()
    }

    pub fn wait_snapshot_since(&self, since: u64, timeout: Duration) -> WidgetSnapshot {
        let Ok(mut guard) = self.inner.lock() else {
            return WidgetSnapshot::default();
        };
        if guard.snapshot.version > since || guard.shutdown || timeout.is_zero() {
            return guard.snapshot.clone();
        }
        let deadline = Instant::now() + timeout;
        while guard.snapshot.version <= since && !guard.shutdown {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match self.changed.wait_timeout(guard, remaining) {
                Ok((next, _)) => guard = next,
                Err(_) => return WidgetSnapshot::default(),
            }
        }
        guard.snapshot.clone()
    }

    pub fn shutdown(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.shutdown = true;
            self.changed.notify_all();
        }
    }

    pub fn execute(&self, entity_id: &str, action: ExecuteAction) -> Result<WidgetState> {
        let (domain, kind, default_action) = validate_widget_entity_id(entity_id)?;
        let domain = domain.to_owned();
        let _ = self.watch_entity(entity_id)?;

        let settings = self
            .ha_settings
            .read()
            .map_err(|_| anyhow!("HA settings lock poisoned"))?
            .clone();
        ensure!(
            settings.configured(),
            "Home Assistant is not configured in HexaAgent"
        );

        let ha_action = match (kind, action) {
            (_, ExecuteAction::Refresh) => HaAction::Read,
            (WidgetKind::Button, ExecuteAction::Trigger | ExecuteAction::Toggle) => default_action,
            (WidgetKind::Switch, ExecuteAction::Toggle | ExecuteAction::Trigger) => {
                HaAction::Toggle
            }
            (WidgetKind::Switch, ExecuteAction::On) => HaAction::On,
            (WidgetKind::Switch, ExecuteAction::Off) => HaAction::Off,
            (WidgetKind::Sensor, _) => HaAction::Read,
            _ => bail!("Action '{action:?}' is not valid for '{entity_id}'"),
        };

        if ha_action == HaAction::Read {
            let entity = home_assistant::entity_state(&settings, entity_id)?;
            self.apply_entity_response(&entity, true);
        } else {
            home_assistant::execute(&settings, entity_id, ha_action)?;
            if kind == WidgetKind::Switch {
                match home_assistant::entity_state(&settings, entity_id) {
                    Ok(entity) => self.apply_entity_response(&entity, true),
                    Err(_) => {
                        let optimistic = match ha_action {
                            HaAction::On => Some("on"),
                            HaAction::Off => Some("off"),
                            HaAction::Toggle => self
                                .inner
                                .lock()
                                .ok()
                                .and_then(|g| g.states.get(entity_id).cloned())
                                .map(|c| {
                                    if c.state.eq_ignore_ascii_case("on") {
                                        "off"
                                    } else {
                                        "on"
                                    }
                                }),
                            _ => None,
                        };
                        if let Some(next) = optimistic {
                            self.apply_updates(&[EntityStateUpdate {
                                entity_id: entity_id.to_owned(),
                                state: next.into(),
                                unit: None,
                                friendly_name: None,
                                device_class: None,
                                updated_at: unix_now_secs(),
                            }]);
                        }
                    }
                }
            }
        }

        let guard = self
            .inner
            .lock()
            .map_err(|_| anyhow!("Widget store lock poisoned"))?;
        Ok(build_widget_state(
            entity_id,
            &domain,
            kind,
            guard.states.get(entity_id),
            catalog_label_for(&guard.catalog, entity_id),
            guard.ha_status == HaStatus::Connected,
            unix_now_secs(),
        ))
    }

    pub fn refresh_all(&self) -> Result<WidgetSnapshot> {
        let settings = self
            .ha_settings
            .read()
            .map_err(|_| anyhow!("HA settings lock poisoned"))?
            .clone();
        ensure!(
            settings.configured(),
            "Home Assistant is not configured in HexaAgent"
        );
        if let Ok(mut guard) = self.inner.lock() {
            guard.catalog = None;
        }
        let watched = self.watched_entity_ids();
        let mut updates = Vec::with_capacity(watched.len());
        let now = unix_now_secs();
        for entity_id in watched {
            if let Ok(entity) = home_assistant::entity_state(&settings, &entity_id) {
                updates.push(EntityStateUpdate {
                    entity_id: entity.entity_id.clone(),
                    state: entity.state.clone(),
                    unit: entity.unit().map(str::to_owned),
                    friendly_name: Some(entity.name().to_owned()),
                    device_class: entity.device_class().map(str::to_owned),
                    updated_at: now,
                });
            }
        }
        self.apply_updates(&updates);
        Ok(self.snapshot())
    }

    fn apply_entity_response(&self, entity: &HaEntity, trigger_reload: bool) {
        let update = EntityStateUpdate {
            entity_id: entity.entity_id.clone(),
            state: entity.state.clone(),
            unit: entity.unit().map(str::to_owned),
            friendly_name: Some(entity.name().to_owned()),
            device_class: entity.device_class().map(str::to_owned),
            updated_at: unix_now_secs(),
        };
        if trigger_reload {
            self.apply_updates(&[update]);
        } else {
            if let Ok(mut guard) = self.inner.lock()
                && guard.enabled
            {
                guard.states.insert(
                    update.entity_id,
                    CachedEntity {
                        state: update.state,
                        unit: update.unit,
                        friendly_name: update.friendly_name,
                        device_class: update.device_class,
                        updated_at: update.updated_at,
                    },
                );
            }
            self.rebuild_and_persist(false, false);
        }
    }

    fn rebuild_and_persist(&self, urgent: bool, notify_os: bool) {
        let (snapshot, should_reload) = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            let now = unix_now_secs();
            let next_version = guard.snapshot.version.wrapping_add(1).max(1);
            let snapshot = if !guard.enabled {
                WidgetSnapshot {
                    version: next_version,
                    ha_status: "disabled".into(),
                    updated_at: now,
                    items: Vec::new(),
                }
            } else {
                let ha_connected = guard.ha_status == HaStatus::Connected;
                let items: Vec<WidgetState> = guard
                    .watched
                    .iter()
                    .filter_map(|entity_id| {
                        let (domain, kind, _) = validate_widget_entity_id(entity_id).ok()?;
                        Some(build_widget_state(
                            entity_id,
                            domain,
                            kind,
                            guard.states.get(entity_id),
                            catalog_label_for(&guard.catalog, entity_id),
                            ha_connected,
                            now,
                        ))
                    })
                    .collect();

                WidgetSnapshot {
                    version: next_version,
                    ha_status: ha_status_key(guard.ha_status).into(),
                    updated_at: now,
                    items,
                }
            };
            guard.snapshot = snapshot.clone();
            let reload = notify_os
                && (urgent
                    || guard
                        .last_reload
                        .is_none_or(|prev| prev.elapsed() >= RELOAD_MIN_INTERVAL));
            if reload {
                guard.last_reload = Some(Instant::now());
            }
            self.changed.notify_all();
            (snapshot, reload)
        };

        if let Err(error) = write_state_snapshot(&self.config_path, &snapshot) {
            log(
                &self.config_path,
                &format!("Could not persist widget state snapshot: {error:#}"),
            );
        }
        if should_reload {
            notify_platform_reload(&snapshot);
        }
    }
}

fn build_catalog_entries(entities: Vec<HaEntity>, now: u64) -> Vec<CatalogEntry> {
    let mut entries: Vec<CatalogEntry> = entities
        .into_iter()
        .filter_map(|entity| {
            let (domain, kind, _) = validate_widget_entity_id(&entity.entity_id).ok()?;
            let domain = domain.to_owned();
            let label = entity.name().trim().to_owned();
            let unit = entity.unit().map(str::to_owned);
            let device_class = entity.device_class().map(str::to_owned);
            Some(CatalogEntry {
                entity_id: entity.entity_id,
                label,
                kind,
                domain,
                state: entity.state,
                unit,
                device_class,
                updated_at: now,
            })
        })
        .collect();
    entries.sort_by(|a, b| {
        a.label
            .to_ascii_lowercase()
            .cmp(&b.label.to_ascii_lowercase())
            .then_with(|| a.entity_id.cmp(&b.entity_id))
    });
    entries
}

fn catalog_label_for<'a>(
    catalog: &'a Option<(Instant, Vec<CatalogEntry>)>,
    entity_id: &str,
) -> Option<&'a str> {
    catalog
        .as_ref()?
        .1
        .iter()
        .find(|e| e.entity_id == entity_id)
        .map(|e| e.label.as_str())
}

fn build_widget_state(
    entity_id: &str,
    domain: &str,
    kind: WidgetKind,
    cached: Option<&CachedEntity>,
    catalog_label: Option<&str>,
    ha_connected: bool,
    now: u64,
) -> WidgetState {
    let raw_state = cached.map(|c| c.state.as_str()).unwrap_or(if ha_connected {
        "unknown"
    } else {
        "unavailable"
    });
    let unit = cached.and_then(|c| c.unit.clone());
    let device_class = cached.and_then(|c| c.device_class.as_deref());
    let (display_value, is_on, mut available) =
        format_display_value(kind, domain, device_class, raw_state, unit.as_deref());
    if !ha_connected && cached.is_none() {
        available = false;
    }
    let label = cached
        .and_then(|c| c.friendly_name.as_deref())
        .filter(|s| !s.trim().is_empty())
        .or(catalog_label)
        .unwrap_or(entity_id)
        .to_owned();
    let icon = default_icon_for(domain, device_class).to_owned();
    WidgetState {
        id: entity_id.to_owned(),
        entity_id: entity_id.to_owned(),
        label,
        kind,
        icon,
        state: raw_state.to_owned(),
        unit,
        display_value,
        is_on,
        available,
        updated_at: cached.map_or(now, |c| c.updated_at),
    }
}

fn write_state_snapshot(config_path: &Path, snapshot: &WidgetSnapshot) -> Result<()> {
    ensure_widgets_dir(config_path)?;
    let bytes = serde_json::to_vec(snapshot)?;
    crate::atomic_file::replace(&state_file(config_path), &bytes)?;
    Ok(())
}

fn notify_platform_reload(snapshot: &WidgetSnapshot) {
    #[cfg(target_os = "macos")]
    {
        let _ = snapshot;
        macos::reload_widgets(true, true);
    }
    #[cfg(windows)]
    {
        windows::notify_snapshot_updated(snapshot);
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = snapshot;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_config_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hexa-agent-widgets-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    #[test]
    fn validates_entity_ids_and_watches_persistently() -> Result<()> {
        let path = temp_config_path("watch");
        let dir = path.parent().unwrap().to_owned();
        let res = (|| -> Result<()> {
            assert!(validate_widget_entity_id("light.desk").is_ok());
            assert!(validate_widget_entity_id("button.coffee").is_ok());
            assert!(validate_widget_entity_id("sensor.office_temp").is_ok());
            assert!(validate_widget_entity_id("person.alice").is_err());
            assert!(validate_widget_entity_id("light.bad.id").is_err());

            let calls = Arc::new(AtomicUsize::new(0));
            let calls_cb = Arc::clone(&calls);
            let store = WidgetStore::new(
                path.clone(),
                HaSettings::default(),
                true,
                Some(Arc::new(move || {
                    calls_cb.fetch_add(1, Ordering::Relaxed);
                })),
            );
            assert!(store.watch_entity("light.desk")?);
            assert!(!store.watch_entity("light.desk")?);
            assert!(store.watch_entity("sensor.office_temp")?);
            assert_eq!(calls.load(Ordering::Relaxed), 2);
            assert_eq!(
                store.watched_entity_ids(),
                vec!["light.desk", "sensor.office_temp"]
            );

            // Reloading restores watched entities from widgets/watched.json.
            let reloaded = WidgetStore::new(path.clone(), HaSettings::default(), true, None);
            assert_eq!(
                reloaded.watched_entity_ids(),
                vec!["light.desk", "sensor.office_temp"]
            );
            Ok(())
        })();
        let _ = fs::remove_dir_all(&dir);
        res
    }

    #[test]
    fn snapshot_contains_no_secrets_and_formats_sensors() -> Result<()> {
        let path = temp_config_path("snapshot");
        let dir = path.parent().unwrap().to_owned();
        let res = (|| -> Result<()> {
            let ha = HaSettings {
                url: "https://ha.example.com".into(),
                token: "super-secret-ha-token-12345".into(),
                token_locked: false,
            };
            let store = WidgetStore::new(path.clone(), ha, true, None);
            store.watch_entity("light.desk")?;
            store.watch_entity("sensor.temp")?;
            store.watch_entity("binary_sensor.front_door")?;
            store.set_ha_status(HaStatus::Connected);
            store.apply_updates(&[
                EntityStateUpdate {
                    entity_id: "light.desk".into(),
                    state: "on".into(),
                    unit: None,
                    friendly_name: Some("Desk Lamp".into()),
                    device_class: None,
                    updated_at: 100,
                },
                EntityStateUpdate {
                    entity_id: "sensor.temp".into(),
                    state: "22.4".into(),
                    unit: Some("°C".into()),
                    friendly_name: Some("Office Temp".into()),
                    device_class: Some("temperature".into()),
                    updated_at: 101,
                },
                EntityStateUpdate {
                    entity_id: "binary_sensor.front_door".into(),
                    state: "on".into(),
                    unit: None,
                    friendly_name: Some("Front Door".into()),
                    device_class: Some("door".into()),
                    updated_at: 102,
                },
            ]);
            let snap = store.snapshot();
            assert_eq!(snap.items[0].display_value, "On");
            assert_eq!(snap.items[0].is_on, Some(true));
            assert_eq!(snap.items[0].label, "Desk Lamp");
            assert_eq!(snap.items[1].display_value, "22.4 °C");
            assert_eq!(snap.items[1].icon, "thermometer");
            assert_eq!(snap.items[2].display_value, "Open");
            assert_eq!(snap.items[2].icon, "door");

            let disk = fs::read_to_string(state_file(&path))?;
            assert!(!disk.contains("super-secret-ha-token-12345"));
            assert!(!disk.contains("ha.example.com"));

            // Turning widgets off releases cached states and clears watched entities.
            store.set_enabled(false);
            assert!(store.watched_entity_ids().is_empty());
            let off_snap = store.snapshot();
            assert_eq!(off_snap.ha_status, "disabled");
            assert!(off_snap.items.is_empty());
            Ok(())
        })();
        let _ = fs::remove_dir_all(&dir);
        res
    }
}
