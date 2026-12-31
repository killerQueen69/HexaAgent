//! Reconcile the Wake-on-LAN entries belonging to this desktop.
use super::{Settings, api_url, power_automation, read_registration_file, wake};
use crate::{atomic_file, mqtt_config::Config};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path, sync::Mutex};

static SAVE_LOCK: Mutex<()> = Mutex::new(());
const REGISTRATION_FILE: &str = "home-assistant-wake.json";
const POWER_FILE: &str = "home-assistant-power.json";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct EntryRecord {
    mac: String,
    // Existing Home Assistant entries are reused without claiming ownership.
    owned_entry: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Registration {
    server: String,
    mac: String,
    owned_entry: Option<String>,
    entries: Vec<EntryRecord>,
}

impl Registration {
    fn records(&self) -> Vec<EntryRecord> {
        if !self.entries.is_empty() {
            return self.entries.clone();
        }
        if !self.mac.is_empty() {
            return vec![EntryRecord {
                mac: self.mac.clone(),
                owned_entry: self.owned_entry.clone(),
            }];
        }
        Vec::new()
    }
}

#[derive(Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
struct PowerRegistration {
    server: String,
    node: String,
    mac: String,
    macs: Vec<String>,
    ready: bool,
}

impl PowerRegistration {
    fn mac_list(&self) -> Vec<String> {
        if !self.macs.is_empty() {
            self.macs.clone()
        } else if !self.mac.is_empty() {
            vec![self.mac.clone()]
        } else {
            Vec::new()
        }
    }
}

pub(crate) fn save(path: &Path, cfg: &Config) -> Result<Option<String>> {
    let _lock = SAVE_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("Wake-on-LAN settings are unavailable"))?;
    cfg.validate()?;
    let previous = Config::load(path)?;
    let wake_changed = cfg.remote_wake != previous.remote_wake
        || cfg.native_wake_macs() != previous.native_wake_macs()
        || (cfg.remote_wake == Some(true) && !path.with_file_name(REGISTRATION_FILE).exists());
    let power_changed = cfg.mqtt_power_switch != previous.mqtt_power_switch
        || if cfg.mqtt_power_switch {
            wake_changed || !power_ready(path, cfg)
        } else {
            path.with_file_name(POWER_FILE).exists()
        };
    // Always persist local config.toml even when Home Assistant is down or unconfigured.
    cfg.save(path).context("Could not save config.toml")?;
    if (wake_changed || power_changed)
        && let Err(error) = reconcile_settings(path, cfg, wake_changed, power_changed)
    {
        crate::logging::log(
            path,
            &format!("Home Assistant Wake/Power sync deferred: {error:#}"),
        );
        return Ok(Some(format!(
            "Saved locally; Home Assistant sync pending ({error})."
        )));
    }
    Ok(None)
}

pub(crate) fn is_configured(path: &Path) -> bool {
    path.with_file_name(REGISTRATION_FILE).exists()
        || path.with_file_name(POWER_FILE).exists()
        || Config::load(path).is_ok_and(|config| config.remote_wake == Some(true))
}

pub(crate) fn registered_power_node(path: &Path) -> Option<String> {
    let reg = read_registration::<PowerRegistration>(path, POWER_FILE).ok()??;
    (!reg.node.is_empty()).then_some(reg.node)
}

pub(crate) fn cleanup(
    path: &Path,
    settings: &Settings,
    nodes: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let _lock = SAVE_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("Wake-on-LAN settings are unavailable"))?;
    if !settings.configured() {
        return Ok(());
    }
    let server = api_url(settings, "")?;
    let mut errors = Vec::new();

    let power_file = path.with_file_name(POWER_FILE);
    let previous_power = read_registration::<PowerRegistration>(path, POWER_FILE)?;
    let mut automation_ids = std::collections::BTreeSet::new();
    let mut power_on_server = false;
    if let Some(prev) = &previous_power
        && prev.server == server
    {
        power_on_server = true;
        if !prev.node.is_empty() {
            automation_ids.insert(automation_id(&prev.node));
        }
    }
    for node in nodes {
        if !node.is_empty() {
            automation_ids.insert(automation_id(node));
        }
    }
    let mut power_ok = true;
    for id in automation_ids {
        if let Err(error) = power_automation::remove(settings, &id) {
            power_ok = false;
            errors.push(format!("Power automation '{id}': {error:#}"));
        }
    }
    if power_ok && power_on_server {
        let _ = fs::remove_file(&power_file);
    }

    let wake_file = path.with_file_name(REGISTRATION_FILE);
    if let Some(prev) = read_registration::<Registration>(path, REGISTRATION_FILE)?
        && prev.server == server
    {
        let mut wake_ok = true;
        for entry in prev
            .records()
            .into_iter()
            .filter_map(|record| record.owned_entry)
        {
            if let Err(error) = wake::remove(settings, &entry) {
                wake_ok = false;
                errors.push(format!("Wake-on-LAN entry '{entry}': {error:#}"));
            }
        }
        if wake_ok {
            let _ = fs::remove_file(&wake_file);
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{}", errors.join("; ")))
    }
}

pub(crate) fn sync_saved(path: &Path) -> Result<()> {
    let _lock = SAVE_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("Wake-on-LAN settings are unavailable"))?;
    reconcile_settings(path, &Config::load(path)?, true, true)
}

fn reconcile_settings(
    path: &Path,
    cfg: &Config,
    wake_changed: bool,
    power_changed: bool,
) -> Result<()> {
    let combined = combined_power(cfg);
    if power_changed && !combined {
        sync_power(path, cfg)?;
    }
    if wake_changed {
        reconcile(path, cfg)?;
    }
    if power_changed && combined {
        sync_power(path, cfg)?;
    }
    Ok(())
}

fn automation_id(node: &str) -> String {
    format!("hexagent_{node}_wake")
}

fn combined_power(cfg: &Config) -> bool {
    cfg.mqtt_power_switch && cfg.can_combine_power() && !cfg.host.is_empty()
}

pub(crate) fn power_ready(path: &Path, cfg: &Config) -> bool {
    combined_power(cfg)
        && power_target(path, cfg).is_ok_and(|target| {
            read_registration::<PowerRegistration>(path, POWER_FILE).is_ok_and(|saved| {
                saved.is_some_and(|saved| {
                    saved.ready
                        && saved.server == target.server
                        && saved.node == target.node
                        && saved.mac_list() == target.macs
                })
            })
        })
}

fn power_target(path: &Path, cfg: &Config) -> Result<PowerRegistration> {
    ensure!(
        cfg.can_combine_power() && !cfg.host.is_empty(),
        "Enable Wake-on-LAN, Remote shutdown, and MQTT to combine power"
    );
    let macs = cfg.native_wake_macs();
    ensure!(!macs.is_empty(), "Enter a valid wake adapter MAC address");
    let settings = Settings::load(path)?;
    let server =
        api_url(&settings, "").context("Connect the Home Assistant API to configure Power")?;
    let wake = read_registration::<Registration>(path, REGISTRATION_FILE)?
        .context("Set up Wake-on-LAN before enabling Power")?;
    let wake_macs: Vec<String> = wake.records().into_iter().map(|entry| entry.mac).collect();
    ensure!(
        wake.server == server && wake_macs == macs,
        "Set up Wake-on-LAN before enabling Power"
    );
    Ok(PowerRegistration {
        server,
        node: cfg.node.clone(),
        mac: macs[0].clone(),
        macs,
        ready: true,
    })
}

fn sync_power(path: &Path, cfg: &Config) -> Result<()> {
    let previous = read_registration::<PowerRegistration>(path, POWER_FILE)?;
    let combined = combined_power(cfg);
    if !combined && previous.is_none() {
        return Ok(());
    }
    let settings = Settings::load(path)?;
    let server =
        api_url(&settings, "").context("Connect the Home Assistant API to configure Power")?;
    let file = path.with_file_name(POWER_FILE);
    if let Some(previous) = &previous {
        ensure!(
            previous.server == server,
            "Reconnect the original Home Assistant server to remove the Power automation"
        );
        if !combined || previous.node != cfg.node {
            power_automation::remove(&settings, &automation_id(&previous.node))?;
            fs::remove_file(&file)?;
        }
    }
    if combined {
        let mut target = power_target(path, cfg)?;
        let id = automation_id(&target.node);
        let already_ready = previous.as_ref().is_some_and(|saved| {
            saved.ready
                && saved.server == target.server
                && saved.node == target.node
                && saved.mac_list() == target.macs
        });
        if !already_ready {
            // Record the intent before the request so a lost response can be reconciled.
            target.ready = false;
            atomic_file::replace(&file, &serde_json::to_vec(&target)?)?;
        }
        power_automation::ensure(&settings, &id, &target.node, &target.macs)?;
        if !already_ready {
            target.ready = true;
            atomic_file::replace(&file, &serde_json::to_vec(&target)?)?;
        }
    }
    Ok(())
}

fn read_registration<T: serde::de::DeserializeOwned>(path: &Path, file: &str) -> Result<Option<T>> {
    read_registration_file(&path.with_file_name(file))
}

fn reconcile(path: &Path, cfg: &Config) -> Result<()> {
    let file = path.with_file_name(REGISTRATION_FILE);
    let previous = read_registration::<Registration>(path, REGISTRATION_FILE)?;
    let macs = cfg.native_wake_macs();
    ensure!(
        cfg.remote_wake != Some(true) || !macs.is_empty(),
        "Enter a valid wake adapter MAC address"
    );
    let previous_records = previous
        .as_ref()
        .map(Registration::records)
        .unwrap_or_default();
    let any_owned = previous_records
        .iter()
        .any(|record| record.owned_entry.is_some());
    if macs.is_empty() && !any_owned {
        if previous.is_some() {
            fs::remove_file(&file)?;
        }
        return Ok(());
    }

    let settings = Settings::load(path)?;
    let server =
        api_url(&settings, "").context("Connect the Home Assistant API to configure Wake")?;
    if let Some(previous) = &previous {
        ensure!(
            !any_owned || previous.server == server,
            "Reconnect the original Home Assistant server to remove the Wake entry HexaAgent created"
        );
    }

    let same_server = previous.as_ref().is_some_and(|r| r.server == server);
    let mut prev_by_mac: BTreeMap<String, Option<String>> = if same_server {
        previous_records
            .into_iter()
            .map(|record| (record.mac, record.owned_entry))
            .collect()
    } else {
        BTreeMap::new()
    };

    if macs.is_empty() {
        for entry in prev_by_mac.into_values().flatten() {
            wake::remove(&settings, &entry)?;
        }
        if previous.is_some() {
            fs::remove_file(&file)?;
        }
        return Ok(());
    }

    let mut next_entries = Vec::with_capacity(macs.len());
    let mut created_entries = Vec::new();
    let mut changed = !same_server || prev_by_mac.len() != macs.len();

    for mac in &macs {
        if let Some(existing_owned) = prev_by_mac.remove(mac) {
            let keep = match existing_owned.as_deref() {
                None => true,
                Some(entry) => wake::exists(&settings, entry)?,
            };
            if keep {
                next_entries.push(EntryRecord {
                    mac: mac.clone(),
                    owned_entry: existing_owned,
                });
                continue;
            }
        }
        changed = true;
        let owned_entry = match wake::enable(&settings, mac) {
            Ok(wake::Entry::Created(entry)) => {
                created_entries.push(entry.clone());
                Some(entry)
            }
            Ok(wake::Entry::Existing) => None,
            Err(error) => {
                for entry in created_entries {
                    let _ = wake::remove(&settings, &entry);
                }
                return Err(error);
            }
        };
        next_entries.push(EntryRecord {
            mac: mac.clone(),
            owned_entry,
        });
    }

    if !changed && prev_by_mac.is_empty() {
        return Ok(());
    }

    let registration = Registration {
        server,
        mac: next_entries[0].mac.clone(),
        owned_entry: next_entries[0].owned_entry.clone(),
        entries: next_entries,
    };

    let result = (|| -> Result<()> {
        for entry in prev_by_mac.into_values().flatten() {
            wake::remove(&settings, &entry)?;
        }
        atomic_file::replace(&file, &serde_json::to_vec(&registration)?)?;
        Ok(())
    })();
    if let Err(error) = result {
        for entry in created_entries {
            if wake::remove(&settings, &entry).is_err() {
                return Err(error.context("Could not finish Wake setup or remove the new entry"));
            }
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_records_support_legacy_and_multi_mac_formats() -> Result<()> {
        let legacy: Registration = serde_json::from_str(
            r#"{"server":"http://ha.local:8123","mac":"00:11:22:33:44:55","owned_entry":"e1"}"#,
        )?;
        assert_eq!(
            legacy.records(),
            vec![EntryRecord {
                mac: "00:11:22:33:44:55".into(),
                owned_entry: Some("e1".into()),
            }]
        );

        let multi: Registration = serde_json::from_str(
            r#"{"server":"http://ha.local:8123","mac":"00:11:22:33:44:55","entries":[{"mac":"00:11:22:33:44:55","owned_entry":"e1"},{"mac":"66:77:88:99:aa:bb","owned_entry":null}]}"#,
        )?;
        assert_eq!(multi.records().len(), 2);
        assert_eq!(multi.records()[1].mac, "66:77:88:99:aa:bb");

        let legacy_power: PowerRegistration = serde_json::from_str(
            r#"{"server":"http://ha.local:8123","node":"pc","mac":"00:11:22:33:44:55","ready":true}"#,
        )?;
        assert_eq!(legacy_power.mac_list(), vec!["00:11:22:33:44:55"]);
        Ok(())
    }

    #[test]
    fn save_persists_local_config_even_when_ha_is_down() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "hexa-wake-offline-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");

        // Configure an unreachable Home Assistant server and stale power registration.
        let dead_ha = Settings {
            url: "http://127.0.0.1:1".into(),
            token: "dead-token".into(),
            token_locked: false,
        };
        fs::write(
            dir.join("home-assistant.json"),
            serde_json::to_vec(&dead_ha)?,
        )?;
        let stale_power = PowerRegistration {
            server: "http://127.0.0.1:1/api/".into(),
            node: "desktop".into(),
            mac: "00:11:22:33:44:55".into(),
            macs: vec!["00:11:22:33:44:55".into()],
            ready: true,
        };
        fs::write(dir.join(POWER_FILE), serde_json::to_vec(&stale_power)?)?;

        let cfg = Config {
            host: String::new(),
            node: "desktop".into(),
            remote_wake: Some(false),
            mqtt_power_switch: false,
            ..Config::default()
        };
        let warning = save(&path, &cfg)?;
        assert!(warning.is_some(), "expected deferred HA sync warning");
        let loaded = Config::load(&path)?;
        assert!(loaded.host.is_empty());
        assert_eq!(loaded.remote_wake, Some(false));
        assert!(!loaded.mqtt_power_switch);

        let _ = fs::remove_dir_all(dir);
        Ok(())
    }
}
