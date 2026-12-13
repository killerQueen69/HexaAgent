//! Own the MQTT wake automation used by the Power switch.
use super::{Settings, checked_node, get_optional_json, mutate_config_resource};
use anyhow::{Result, anyhow, ensure};
use serde_json::Value;

const OWNER: &str = "HexaAgent manages this MQTT wake action.";
const MAX_ID: usize = 128;

pub(super) fn ensure(settings: &Settings, id: &str, node: &str, macs: &[String]) -> Result<()> {
    checked_id(id)?;
    checked_node(node, "Invalid Power automation node")?;
    ensure!(!macs.is_empty(), "Invalid Power automation MAC address");
    let macs: Vec<String> = macs
        .iter()
        .map(|mac| checked_mac(mac))
        .collect::<Result<_>>()?;
    let desired = definition(node, &macs);
    let existing = get(settings, id)?;
    if let Some(existing) = &existing {
        if existing["description"] != OWNER {
            return Err(anyhow!("Home Assistant automation ID is already in use"));
        }
        if comparable(existing) == comparable(&desired) {
            return Ok(());
        }
    }
    request(settings, "POST", id, Some(desired))?;
    Ok(())
}

pub(super) fn remove(settings: &Settings, id: &str) -> Result<()> {
    checked_id(id)?;
    let Some(existing) = get(settings, id)? else {
        return Ok(());
    };
    // A failed setup may leave an unrelated automation at the reserved ID.
    if existing["description"] != OWNER {
        return Ok(());
    }
    request(settings, "DELETE", id, None)?;
    Ok(())
}

fn definition(node: &str, macs: &[String]) -> Value {
    let topic = format!("hexa-agent/{node}/power/set");
    let power_switch = format!("switch.{node}_power");
    let escaped_macs = serde_json::to_string(macs).expect("string serialization cannot fail");
    let wake_buttons = format!(
        r#"{{% set target_macs = {escaped_macs} %}}
{{% set ns = namespace(buttons=[]) %}}
{{% for mac in target_macs %}}
  {{% set found = namespace(items=[]) %}}
  {{% for entity in integration_entities('wake_on_lan') %}}
    {{% if entity.startswith('button.') and ('mac', mac) in (device_attr(entity, 'connections') or []) %}}
      {{% set found.items = found.items + [entity] %}}
    {{% endif %}}
  {{% endfor %}}
  {{% if found.items | length == 1 %}}
    {{% set ns.buttons = ns.buttons + found.items %}}
  {{% endif %}}
{{% endfor %}}
{{{{ ns.buttons }}}}"#
    );
    serde_json::json!({
        "alias": format!("HexaAgent wake for {node}"),
        "description": OWNER,
        "mode": "single",
        "initial_state": true,
        "triggers": [{
            "trigger": "mqtt",
            "topic": topic,
            "qos": 0
        }],
        "conditions": [
            {
                "condition": "template",
                "value_template": r#"{% set body = trigger.payload_json | default({}) %}
{% set now_us = (as_timestamp(now()) * 1000000) | int %}
{{ trigger.payload | length <= 128 and body is mapping and body.get('action') == 'wake'
   and body.get('id') is integer and now_us - 10000000 <= body.id <= now_us + 2000000 }}"#
            },
            {
                "condition": "not",
                "conditions": [{
                    "condition": "state",
                    "entity_id": power_switch,
                    "state": "on"
                }]
            }
        ],
        "actions": [
            {"variables": {"wake_buttons": wake_buttons}},
            {"condition": "template", "value_template": "{{ wake_buttons | length > 0 }}"},
            {"action": "button.press", "target": {"entity_id": "{{ wake_buttons }}"}}
        ]
    })
}

fn comparable(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(object) = value.as_object_mut() {
        object.remove("id");
    }
    value
}

fn get(settings: &Settings, id: &str) -> Result<Option<Value>> {
    get_optional_json(settings, &format!("config/automation/config/{id}"))
}

fn request(settings: &Settings, method: &str, id: &str, body: Option<Value>) -> Result<()> {
    mutate_config_resource(
        settings,
        method,
        &format!("config/automation/config/{id}"),
        body,
        "Home Assistant did not confirm the Power automation change",
    )
}

fn checked_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= MAX_ID
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "Invalid Power automation ID"
    );
    Ok(())
}

fn checked_mac(mac: &str) -> Result<String> {
    let bytes = mac.as_bytes();
    ensure!(
        bytes.len() == 17
            && bytes.iter().enumerate().all(|(i, byte)| {
                if i % 3 == 2 {
                    *byte == b':'
                } else {
                    byte.is_ascii_hexdigit()
                }
            }),
        "Invalid Power automation MAC address"
    );
    Ok(mac.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_automation_definition_handles_single_and_multiple_macs() {
        let single = definition("pc", &["00:11:22:33:44:55".into()]);
        let template = single["actions"][0]["variables"]["wake_buttons"]
            .as_str()
            .unwrap();
        assert!(template.contains("00:11:22:33:44:55"));
        assert_eq!(
            single["conditions"][1],
            serde_json::json!({
                "condition": "not",
                "conditions": [{
                    "condition": "state",
                    "entity_id": "switch.pc_power",
                    "state": "on"
                }]
            })
        );
        assert_eq!(
            single["actions"][2]["target"]["entity_id"],
            "{{ wake_buttons }}"
        );

        let multi = definition(
            "pc",
            &["00:11:22:33:44:55".into(), "66:77:88:99:aa:bb".into()],
        );
        let multi_template = multi["actions"][0]["variables"]["wake_buttons"]
            .as_str()
            .unwrap();
        assert!(multi_template.contains("00:11:22:33:44:55"));
        assert!(multi_template.contains("66:77:88:99:aa:bb"));
    }
}
