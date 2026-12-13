use super::{Settings, checked_entry_id, config_entry_exists, delete_config_entry, post_json_with};
use anyhow::{Result, anyhow, ensure};

pub(crate) enum Entry {
    Created(String),
    Existing,
}

pub(crate) fn enable(settings: &Settings, mac: &str) -> Result<Entry> {
    let flow = post_json_with(
        settings,
        "config/config_entries/flow",
        serde_json::json!({
            "handler": "wake_on_lan"
        }),
        config_status_error,
    )?;
    ensure!(
        flow["type"] == "form" && flow["step_id"] == "user",
        "Unexpected Home Assistant Wake-on-LAN setup response"
    );
    let flow_id = checked_entry_id(&flow["flow_id"], "flow")?;

    let result = post_json_with(
        settings,
        &format!("config/config_entries/flow/{flow_id}"),
        serde_json::json!({ "mac": mac }),
        config_status_error,
    )?;
    match result["type"].as_str() {
        Some("create_entry") => Ok(Entry::Created(
            checked_entry_id(&result["result"]["entry_id"], "entry")?.to_owned(),
        )),
        Some("abort") if result["reason"] == "already_configured" => Ok(Entry::Existing),
        _ => Err(anyhow!(
            "Home Assistant did not create the Wake-on-LAN entry"
        )),
    }
}

pub(crate) fn exists(settings: &Settings, entry_id: &str) -> Result<bool> {
    config_entry_exists(settings, "wake_on_lan", entry_id)
}

pub(crate) fn remove(settings: &Settings, entry_id: &str) -> Result<()> {
    delete_config_entry(settings, "wake_on_lan", entry_id, config_status_error)
}

fn config_status_error(code: u16) -> anyhow::Error {
    match code {
        401 => anyhow!(
            "Home Assistant rejected the token (HTTP 401); use a valid administrator long-lived access token"
        ),
        403 => anyhow!(
            "Home Assistant denied this config change (HTTP 403); use an administrator long-lived access token"
        ),
        _ => super::http_status_error(code),
    }
}
