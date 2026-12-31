//! `hexa-agent widget` CLI subcommand for scripts, Waybar/Polybar, and diagnostics.

use super::{
    ExecuteAction, WidgetKind, WidgetSnapshot, WidgetState,
    bridge::{BridgeInfo, client_request},
    bridge_file, state_file,
};
use anyhow::{Context, Result, anyhow, bail};
use std::{
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

pub const WIDGET_CLI_ARG: &str = "widget";

pub fn run(args: &[String]) -> ExitCode {
    match run_inner(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hexa-agent widget: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> &'static str {
    "Usage:
  hexa-agent widget [--config PATH] list [--all] [--kind <button|switch|sensor>] [--json]
  hexa-agent widget [--config PATH] state <entity_id> [--json]
  hexa-agent widget [--config PATH] trigger <entity_id>
  hexa-agent widget [--config PATH] toggle <entity_id>
  hexa-agent widget [--config PATH] set <entity_id> <on|off>
  hexa-agent widget [--config PATH] refresh [--json]
  hexa-agent widget [--config PATH] watch [--json]
  hexa-agent widget [--config PATH] waybar <entity_id>"
}

fn run_inner(args: &[String]) -> Result<()> {
    let mut config_override: Option<PathBuf> = None;
    let mut rest: Vec<&str> = Vec::with_capacity(args.len());
    let mut idx = 0;
    while idx < args.len() {
        if args[idx] == "--config" {
            let Some(value) = args.get(idx + 1) else {
                bail!("--config requires a path");
            };
            config_override = Some(PathBuf::from(value));
            idx += 2;
        } else if let Some(value) = args[idx].strip_prefix("--config=") {
            config_override = Some(PathBuf::from(value));
            idx += 1;
        } else {
            rest.push(args[idx].as_str());
            idx += 1;
        }
    }

    let Some(&cmd) = rest.first() else {
        println!("{}", usage());
        return Ok(());
    };
    if matches!(cmd, "-h" | "--help" | "help") {
        println!("{}", usage());
        return Ok(());
    }

    let json_flag = rest.contains(&"--json");
    let all_flag = rest.contains(&"--all");
    let mut kind_filter: Option<&str> = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut r_idx = 1;
    while r_idx < rest.len() {
        let arg = rest[r_idx];
        if arg == "--json" || arg == "--all" {
            r_idx += 1;
        } else if arg == "--kind" {
            kind_filter = rest.get(r_idx + 1).copied();
            r_idx += 2;
        } else if let Some(val) = arg.strip_prefix("--kind=") {
            kind_filter = Some(val);
            r_idx += 1;
        } else {
            positional.push(arg);
            r_idx += 1;
        }
    }
    let config_path = resolve_cli_config_path(config_override)?;

    match cmd {
        "list" => {
            let snapshot = if all_flag || kind_filter.is_some() {
                fetch_entities(&config_path, kind_filter)?
            } else {
                let snap = fetch_snapshot(&config_path)?;
                if snap.items.is_empty() {
                    fetch_entities(&config_path, None).unwrap_or(snap)
                } else {
                    snap
                }
            };
            if json_flag {
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
            } else if snapshot.items.is_empty() {
                println!(
                    "No widget entities available (HA status: {})",
                    snapshot.ha_status
                );
            } else {
                for item in &snapshot.items {
                    println!(
                        "{}\t{}\t{}\t{}",
                        item.entity_id,
                        item.kind.label(),
                        item.label,
                        item.display_value
                    );
                }
            }
            Ok(())
        }
        "state" => {
            let id = positional
                .first()
                .copied()
                .ok_or_else(|| anyhow!("Missing entity_id"))?;
            let item = fetch_entity(&config_path, id)?;
            if json_flag {
                println!("{}", serde_json::to_string_pretty(&item)?);
            } else {
                println!("{}", item.display_value);
            }
            Ok(())
        }
        "trigger" | "toggle" => {
            let id = positional
                .first()
                .copied()
                .ok_or_else(|| anyhow!("Missing widget id"))?;
            let action = if cmd == "trigger" {
                ExecuteAction::Trigger
            } else {
                ExecuteAction::Toggle
            };
            let state = execute_via_bridge(&config_path, id, action)?;
            if json_flag {
                println!("{}", serde_json::to_string_pretty(&state)?);
            } else {
                println!("{}: {}", state.label, state.display_value);
            }
            Ok(())
        }
        "set" => {
            let id = positional
                .first()
                .copied()
                .ok_or_else(|| anyhow!("Missing widget id"))?;
            let val = positional
                .get(1)
                .copied()
                .ok_or_else(|| anyhow!("Missing value ('on' or 'off')"))?;
            let action = match val.to_ascii_lowercase().as_str() {
                "on" | "true" | "1" => ExecuteAction::On,
                "off" | "false" | "0" => ExecuteAction::Off,
                _ => bail!("Expected 'on' or 'off', got '{val}'"),
            };
            let state = execute_via_bridge(&config_path, id, action)?;
            if json_flag {
                println!("{}", serde_json::to_string_pretty(&state)?);
            } else {
                println!("{}: {}", state.label, state.display_value);
            }
            Ok(())
        }
        "refresh" => {
            let info = load_bridge_info(&config_path)?;
            let (status, body) = client_request(
                &info,
                "POST",
                "/v1/refresh",
                Some(b"{}"),
                Duration::from_secs(10),
            )?;
            if status != 200 {
                bail!("Refresh failed (HTTP {status}): {}", extract_error(&body));
            }
            let snapshot: WidgetSnapshot = serde_json::from_slice(&body)?;
            if json_flag {
                println!("{}", serde_json::to_string_pretty(&snapshot)?);
            } else {
                println!("Refreshed {} widget(s)", snapshot.items.len());
            }
            Ok(())
        }
        "watch" => {
            let info = load_bridge_info(&config_path)?;
            let mut version = 0u64;
            loop {
                let path = if version == 0 {
                    "/v1/state".to_owned()
                } else {
                    format!("/v1/state?since={version}&wait=25")
                };
                let (status, body) =
                    client_request(&info, "GET", &path, None, Duration::from_secs(30))?;
                if status != 200 {
                    bail!("Bridge returned HTTP {status}: {}", extract_error(&body));
                }
                let snapshot: WidgetSnapshot = serde_json::from_slice(&body)?;
                if snapshot.version != version {
                    version = snapshot.version;
                    if json_flag {
                        println!("{}", serde_json::to_string(&snapshot)?);
                    } else {
                        for item in &snapshot.items {
                            println!("{} = {}", item.id, item.display_value);
                        }
                    }
                }
            }
        }
        "waybar" => {
            let id = positional
                .first()
                .copied()
                .ok_or_else(|| anyhow!("Missing entity_id"))?;
            let item = fetch_entity(&config_path, id)?;
            let ha_status = fetch_snapshot(&config_path)
                .map(|s| s.ha_status)
                .unwrap_or_else(|_| "connected".into());
            println!("{}", format_waybar_json(&item, &ha_status));
            Ok(())
        }
        other => bail!("Unknown subcommand '{other}'.\n{}", usage()),
    }
}

pub fn format_waybar_json(item: &WidgetState, ha_status: &str) -> String {
    let class = if !item.available || ha_status != "connected" {
        "offline"
    } else if item.is_on == Some(true) {
        "on"
    } else if item.is_on == Some(false) {
        "off"
    } else {
        match item.kind {
            WidgetKind::Button => "button",
            WidgetKind::Switch => "switch",
            WidgetKind::Sensor => "sensor",
        }
    };
    let text = match item.kind {
        WidgetKind::Sensor => item.display_value.clone(),
        WidgetKind::Switch => format!("{}: {}", item.label, item.display_value),
        WidgetKind::Button => item.label.clone(),
    };
    let tooltip = format!(
        "{} ({})\nState: {}\nHA: {}",
        item.label, item.entity_id, item.display_value, ha_status
    );
    serde_json::json!({
        "text": text,
        "tooltip": tooltip,
        "class": class,
        "alt": item.icon,
    })
    .to_string()
}

fn fetch_snapshot(config_path: &Path) -> Result<WidgetSnapshot> {
    if let Ok(info) = load_bridge_info(config_path)
        && let Ok((200, body)) =
            client_request(&info, "GET", "/v1/state", None, Duration::from_secs(3))
        && let Ok(snap) = serde_json::from_slice::<WidgetSnapshot>(&body)
    {
        return Ok(snap);
    }
    let bytes = fs::read(state_file(config_path)).context(
        "HexaAgent is not running and no cached widget snapshot was found. Launch HexaAgent first.",
    )?;
    serde_json::from_slice(&bytes).context("Invalid cached widgets/state.json")
}

fn fetch_entities(config_path: &Path, kind: Option<&str>) -> Result<WidgetSnapshot> {
    let info = load_bridge_info(config_path)?;
    let path = match kind {
        Some(k) => format!("/v1/entities?kind={k}"),
        None => "/v1/entities".to_owned(),
    };
    let (status, body) = client_request(&info, "GET", &path, None, Duration::from_secs(5))?;
    if status != 200 {
        bail!(
            "List entities failed (HTTP {status}): {}",
            extract_error(&body)
        );
    }
    serde_json::from_slice(&body).context("Invalid entities snapshot")
}

fn fetch_entity(config_path: &Path, entity_id: &str) -> Result<WidgetState> {
    if let Ok(info) = load_bridge_info(config_path) {
        let path = format!("/v1/entity?id={entity_id}");
        let (status, body) = client_request(&info, "GET", &path, None, Duration::from_secs(5))?;
        if status == 200 {
            return serde_json::from_slice(&body).context("Invalid entity state response");
        }
        bail!(
            "Entity '{entity_id}' failed (HTTP {status}): {}",
            extract_error(&body)
        );
    }
    let snapshot = fetch_snapshot(config_path)?;
    snapshot
        .items
        .into_iter()
        .find(|w| w.entity_id == entity_id || w.id == entity_id)
        .ok_or_else(|| anyhow!("Entity '{entity_id}' not found in cached snapshot"))
}

fn execute_via_bridge(config_path: &Path, id: &str, action: ExecuteAction) -> Result<WidgetState> {
    let info = load_bridge_info(config_path)?;
    let payload = serde_json::to_vec(&serde_json::json!({
        "entity_id": id,
        "action": action,
    }))?;
    let (status, body) = client_request(
        &info,
        "POST",
        "/v1/execute",
        Some(&payload),
        Duration::from_secs(10),
    )?;
    if status != 200 {
        bail!("Execute failed (HTTP {status}): {}", extract_error(&body));
    }
    serde_json::from_slice(&body).context("Invalid widget execute response")
}

fn load_bridge_info(config_path: &Path) -> Result<BridgeInfo> {
    let path = bridge_file(config_path);
    let bytes = fs::read(&path).with_context(|| {
        format!(
            "HexaAgent widget bridge is not running ({} not found)",
            path.display()
        )
    })?;
    serde_json::from_slice(&bytes).context("Invalid widgets/bridge.json")
}

fn extract_error(body: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_owned))
        .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_owned())
}

fn resolve_cli_config_path(override_path: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = override_path {
        return Ok(path);
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let candidate = home.join("Library/Application Support/HexaAgent/config.toml");
            if candidate.parent().is_some_and(Path::is_dir) {
                return Ok(candidate);
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let mut candidates = Vec::new();
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            candidates.push(xdg.join("HexaAgent/config.toml"));
        }
        if let Some(home) = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            candidates.push(home.join(".config/HexaAgent/config.toml"));
            // Flatpak host fallback
            candidates
                .push(home.join(".var/app/homes.hexatech.HexaAgent/config/HexaAgent/config.toml"));
        }
        for c in &candidates {
            if bridge_file(c).is_file() || state_file(c).is_file() || c.is_file() {
                return Ok(c.clone());
            }
        }
        if let Some(first) = candidates.into_iter().next() {
            return Ok(first);
        }
    }
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            let candidate = local.join("HexaAgent").join("config.toml");
            if candidate.parent().is_some_and(Path::is_dir) {
                return Ok(candidate);
            }
        }
    }
    Ok(PathBuf::from("config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_waybar_payload() {
        let item = WidgetState {
            id: "sensor_temp".into(),
            entity_id: "sensor.temp".into(),
            label: "Office Temp".into(),
            kind: WidgetKind::Sensor,
            icon: "thermometer".into(),
            state: "22.4".into(),
            unit: Some("°C".into()),
            display_value: "22.4 °C".into(),
            is_on: None,
            available: true,
            updated_at: 100,
        };
        let parsed: serde_json::Value =
            serde_json::from_str(&format_waybar_json(&item, "connected")).unwrap();
        assert_eq!(parsed["text"], "22.4 °C");
        assert_eq!(parsed["class"], "sensor");
        assert_eq!(parsed["alt"], "thermometer");
    }
}
