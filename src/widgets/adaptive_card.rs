//! Adaptive Card v1.5 JSON builders for Windows 11 Widgets Board.
//! Pure data module compiled on all platforms so unit tests run everywhere.

use super::{WidgetKind, WidgetSnapshot, WidgetState};
use serde_json::{Value, json};

pub fn single_entity_card(
    snapshot: &WidgetSnapshot,
    selected_id: Option<&str>,
    custom_name: Option<&str>,
    editing: bool,
) -> Value {
    if editing {
        return picker_card(snapshot, selected_id, custom_name);
    }
    let item = selected_id.and_then(|id| {
        snapshot
            .items
            .iter()
            .find(|w| w.entity_id == id || w.id == id)
    });

    let Some(item) = item else {
        if !snapshot.items.is_empty() {
            return picker_card(snapshot, selected_id, custom_name);
        }
        return empty_card(
            "HexaAgent Widgets",
            "Connect Home Assistant and enable Native widgets in HexaAgent → Settings.",
        );
    };

    let display_label = custom_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(item.label.as_str());

    let mut body = vec![
        json!({
            "type": "TextBlock",
            "text": display_label,
            "weight": "Bolder",
            "size": "Medium",
            "wrap": true,
            "maxLines": 2
        }),
        json!({
            "type": "TextBlock",
            "text": item.display_value,
            "size": if item.kind == WidgetKind::Sensor { "ExtraLarge" } else { "Large" },
            "weight": "Bolder",
            "color": value_color(item),
            "spacing": "Small"
        }),
        json!({
            "type": "TextBlock",
            "text": status_subtitle(snapshot, item),
            "size": "Small",
            "isSubtle": true,
            "spacing": "None"
        }),
    ];

    let action = match item.kind {
        WidgetKind::Switch => json!({
            "type": "Action.Execute",
            "title": if item.is_on == Some(true) { "Turn Off" } else { "Turn On" },
            "verb": "toggle",
            "data": { "id": item.entity_id }
        }),
        WidgetKind::Button => json!({
            "type": "Action.Execute",
            "title": "Trigger",
            "verb": "trigger",
            "data": { "id": item.entity_id }
        }),
        WidgetKind::Sensor => json!({
            "type": "Action.Execute",
            "title": "Refresh",
            "verb": "refresh",
            "data": { "id": item.entity_id }
        }),
    };

    body.push(json!({
        "type": "ActionSet",
        "spacing": "Medium",
        "actions": [
            action,
            json!({
                "type": "Action.Execute",
                "title": "Edit",
                "verb": "edit_config"
            })
        ]
    }));

    json!({
        "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
        "type": "AdaptiveCard",
        "version": "1.5",
        "body": body
    })
}

fn picker_card(
    snapshot: &WidgetSnapshot,
    selected_id: Option<&str>,
    custom_name: Option<&str>,
) -> Value {
    let choices: Vec<Value> = snapshot
        .items
        .iter()
        .take(64)
        .map(|item| {
            json!({
                "title": format!("{} ({})", item.label, item.entity_id),
                "value": item.entity_id
            })
        })
        .collect();
    json!({
        "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
        "type": "AdaptiveCard",
        "version": "1.5",
        "body": [
            {
                "type": "TextBlock",
                "text": "Configure Home Assistant Widget",
                "weight": "Bolder",
                "size": "Medium"
            },
            {
                "type": "Input.ChoiceSet",
                "id": "entity_id",
                "label": "Entity",
                "style": "filtered",
                "placeholder": "Search entities…",
                "value": selected_id.unwrap_or(""),
                "choices": choices
            },
            {
                "type": "Input.Text",
                "id": "custom_name",
                "label": "Custom name (optional)",
                "placeholder": "Leave blank to use Home Assistant name",
                "value": custom_name.unwrap_or("")
            }
        ],
        "actions": [
            {
                "type": "Action.Execute",
                "title": "Save",
                "style": "positive",
                "verb": "save_config"
            }
        ]
    })
}

pub fn dashboard_card(snapshot: &WidgetSnapshot, max_items: usize) -> Value {
    if snapshot.items.is_empty() {
        return empty_card(
            "HexaAgent Widgets",
            "Connect Home Assistant and enable Native widgets in HexaAgent → Settings.",
        );
    }

    let mut body = vec![json!({
        "type": "ColumnSet",
        "columns": [
            {
                "type": "Column",
                "width": "stretch",
                "items": [{
                    "type": "TextBlock",
                    "text": "HexaAgent",
                    "weight": "Bolder",
                    "size": "Medium"
                }]
            },
            {
                "type": "Column",
                "width": "auto",
                "items": [{
                    "type": "TextBlock",
                    "text": ha_status_label(&snapshot.ha_status),
                    "size": "Small",
                    "isSubtle": true
                }]
            }
        ]
    })];

    for item in snapshot.items.iter().take(max_items) {
        let right_col = match item.kind {
            WidgetKind::Switch => json!({
                "type": "ActionSet",
                "actions": [{
                    "type": "Action.Execute",
                    "title": if item.is_on == Some(true) { "On" } else { "Off" },
                    "style": if item.is_on == Some(true) { "positive" } else { "default" },
                    "verb": "toggle",
                    "data": { "id": item.id }
                }]
            }),
            WidgetKind::Button => json!({
                "type": "ActionSet",
                "actions": [{
                    "type": "Action.Execute",
                    "title": "Run",
                    "verb": "trigger",
                    "data": { "id": item.id }
                }]
            }),
            WidgetKind::Sensor => json!({
                "type": "TextBlock",
                "text": item.display_value,
                "weight": "Bolder",
                "horizontalAlignment": "Right",
                "color": value_color(item)
            }),
        };

        body.push(json!({
            "type": "ColumnSet",
            "separator": true,
            "spacing": "Small",
            "columns": [
                {
                    "type": "Column",
                    "width": "stretch",
                    "verticalContentAlignment": "Center",
                    "items": [{
                        "type": "TextBlock",
                        "text": item.label,
                        "wrap": false,
                        "maxLines": 1
                    }]
                },
                {
                    "type": "Column",
                    "width": "auto",
                    "verticalContentAlignment": "Center",
                    "items": [right_col]
                }
            ]
        }));
    }

    json!({
        "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
        "type": "AdaptiveCard",
        "version": "1.5",
        "body": body,
        "actions": [{
            "type": "Action.Execute",
            "title": "Refresh",
            "verb": "refresh_all"
        }]
    })
}

fn empty_card(title: &str, subtitle: &str) -> Value {
    json!({
        "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
        "type": "AdaptiveCard",
        "version": "1.5",
        "body": [
            { "type": "TextBlock", "text": title, "weight": "Bolder", "size": "Medium" },
            { "type": "TextBlock", "text": subtitle, "isSubtle": true, "wrap": true }
        ]
    })
}

fn value_color(item: &WidgetState) -> &'static str {
    if !item.available {
        return "Warning";
    }
    match item.is_on {
        Some(true) => "Accent",
        _ => "Default",
    }
}

fn status_subtitle(snapshot: &WidgetSnapshot, item: &WidgetState) -> String {
    if snapshot.ha_status != "connected" {
        return ha_status_label(&snapshot.ha_status).into();
    }
    item.kind.label().into()
}

fn ha_status_label(status: &str) -> &'static str {
    match status {
        "connected" => "Connected",
        "connecting" => "Connecting…",
        "offline" => "HA offline",
        "auth_error" => "HA auth error",
        _ => "Not connected",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_single_and_dashboard_cards() {
        let snapshot = WidgetSnapshot {
            version: 1,
            ha_status: "connected".into(),
            updated_at: 100,
            items: vec![
                WidgetState {
                    id: "light_desk".into(),
                    entity_id: "light.desk".into(),
                    label: "Desk Lamp".into(),
                    kind: WidgetKind::Switch,
                    icon: "light".into(),
                    state: "on".into(),
                    unit: None,
                    display_value: "On".into(),
                    is_on: Some(true),
                    available: true,
                    updated_at: 100,
                },
                WidgetState {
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
                },
            ],
        };

        let single = single_entity_card(&snapshot, Some("sensor.temp"), Some("Desk Temp"), false);
        assert_eq!(single["type"], "AdaptiveCard");
        assert_eq!(single["body"][0]["text"], "Desk Temp");
        assert_eq!(single["body"][1]["text"], "22.4 °C");

        let picker = single_entity_card(&snapshot, None, None, false);
        assert_eq!(picker["body"][1]["type"], "Input.ChoiceSet");

        let dash = dashboard_card(&snapshot, 4);
        assert_eq!(dash["type"], "AdaptiveCard");
        assert_eq!(dash["body"].as_array().unwrap().len(), 3);
    }
}
