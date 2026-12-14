use crate::{
    config::PluginConfig,
    focus_target::Target as FocusTarget,
    ha::{DoorState, HaCredentials, HaEntity, HaStatus},
    privacy::MicState,
    protocol::{
        PluginTrayItem, Tone, TrayIconState, UiButton, UiButtonKind, UiDocument, UiNode,
        UiSelectOption, UiToggleItem,
    },
};

pub struct UiSnapshot<'a> {
    pub config: &'a PluginConfig,
    pub creds: &'a HaCredentials,
    pub mic: MicState,
    pub locked: bool,
    pub door_state: DoorState,
    pub ha_status: HaStatus,
    pub door_sensors: &'a [HaEntity],
    pub sensor_filter: &'a str,
    pub focus_targets: &'a [FocusTarget],
    pub notice: Option<(Tone, &'a str)>,
    pub hotkey_error: Option<&'a str>,
}

pub fn mic_label(mic: MicState) -> &'static str {
    match mic {
        MicState::Enabled => "Microphone on",
        MicState::Muted => "Microphones muted",
        MicState::Mixed => "Some inputs muted",
        MicState::Error => "Microphone control error",
        MicState::Unknown => "Microphone state unknown",
    }
}

pub fn status_summary(snap: &UiSnapshot<'_>) -> (String, Tone, String) {
    if snap.locked {
        (
            "Locked".into(),
            Tone::Warn,
            "Door open — microphones muted".into(),
        )
    } else if snap.mic == MicState::Muted {
        ("Muted".into(), Tone::Neutral, "Microphones muted".into())
    } else if snap.mic == MicState::Error {
        (
            "Error".into(),
            Tone::Error,
            "Microphone control error".into(),
        )
    } else if !snap.config.door_protection {
        ("Manual".into(), Tone::Neutral, "Door privacy off".into())
    } else if !snap.creds.configured() {
        (
            "Setup".into(),
            Tone::Warn,
            "Configure Home Assistant in Connections".into(),
        )
    } else if snap.config.door_entity.is_none() {
        ("Setup".into(), Tone::Warn, "Select a door sensor".into())
    } else {
        match snap.ha_status {
            HaStatus::Connected => match snap.door_state {
                DoorState::Open => ("Door open".into(), Tone::Warn, mic_label(snap.mic).into()),
                DoorState::Closed => ("Ready".into(), Tone::Ok, mic_label(snap.mic).into()),
                DoorState::Offline => ("Offline".into(), Tone::Warn, "HA offline".into()),
                DoorState::Unknown => {
                    ("Syncing".into(), Tone::Accent, "Reading door sensor".into())
                }
            },
            HaStatus::Connecting => ("Syncing".into(), Tone::Accent, "Connecting to HA".into()),
            HaStatus::Offline => ("Offline".into(), Tone::Warn, "HA offline".into()),
            HaStatus::AuthenticationFailed => (
                "Auth error".into(),
                Tone::Error,
                "Check Home Assistant token".into(),
            ),
            HaStatus::NotConfigured => ("Setup".into(), Tone::Warn, "HA not configured".into()),
        }
    }
}

pub fn tray_icon_state(snap: &UiSnapshot<'_>) -> Option<TrayIconState> {
    if !snap.config.show_tray_icon_state {
        return None;
    }
    Some(if snap.locked || snap.mic == MicState::Muted {
        TrayIconState::Muted
    } else if snap.mic == MicState::Mixed {
        TrayIconState::Mixed
    } else if snap.mic == MicState::Error {
        TrayIconState::Error
    } else {
        TrayIconState::Normal
    })
}

pub fn build_tray(snap: &UiSnapshot<'_>) -> Option<PluginTrayItem> {
    if !snap.config.show_tray_item {
        return None;
    }
    let can_toggle =
        !snap.locked || (snap.config.allow_mic_override && snap.door_state == DoorState::Open);
    let label = if snap.locked {
        "Mic locked (door open)".to_owned()
    } else if snap.mic == MicState::Muted {
        "Unmute microphone".to_owned()
    } else {
        "Mute microphone".to_owned()
    };
    Some(PluginTrayItem {
        label,
        right_label: None,
        enabled: can_toggle,
        action_id: Some("toggle_mic".into()),
    })
}

pub fn target_id(target: &FocusTarget) -> String {
    serde_json::to_string(target).unwrap_or_default()
}

pub fn build_ui(snap: &UiSnapshot<'_>) -> UiDocument {
    let mut nodes = Vec::new();
    let (badge, tone, detail) = status_summary(snap);

    let toggle_label = if snap.mic == MicState::Muted {
        "Unmute mic"
    } else {
        "Mute mic"
    };
    let can_toggle =
        !snap.locked || (snap.config.allow_mic_override && snap.door_state == DoorState::Open);

    nodes.push(UiNode::Banner {
        tone,
        title: format!("{} — {}", badge, mic_label(snap.mic)),
        detail,
        actions: vec![UiButton {
            id: "toggle_mic".into(),
            label: toggle_label.into(),
            kind: if snap.mic == MicState::Muted {
                UiButtonKind::Primary
            } else {
                UiButtonKind::Secondary
            },
            disabled: !can_toggle,
        }],
    });

    if let Some((ntone, msg)) = snap.notice {
        nodes.push(UiNode::Banner {
            tone: ntone,
            title: msg.to_owned(),
            detail: String::new(),
            actions: Vec::new(),
        });
    }

    if let Some(err) = snap.hotkey_error {
        nodes.push(UiNode::Banner {
            tone: Tone::Error,
            title: "Mic mute shortcut error".into(),
            detail: err.to_owned(),
            actions: Vec::new(),
        });
    }

    nodes.push(UiNode::ToggleGroup {
        title: "Door & Mic Privacy".into(),
        items: vec![
            UiToggleItem {
                id: "door_protection".into(),
                label: "Auto-mute microphone when door opens".into(),
                subtitle:
                    "Locks all inputs while the door sensor is open and restores after 3s closed"
                        .into(),
                checked: snap.config.door_protection,
            },
            UiToggleItem {
                id: "allow_mic_override".into(),
                label: "Allow manual unmute while door is open".into(),
                subtitle: "Lets you manually override the privacy lock until the door closes"
                    .into(),
                checked: snap.config.allow_mic_override,
            },
            UiToggleItem {
                id: "restore_focus_on_close".into(),
                label: "Restore previous window when door closes".into(),
                subtitle: "Returns focus to the window you were using before the door opened"
                    .into(),
                checked: snap.config.restore_focus_on_close,
            },
        ],
    });

    // Door sensor selector + optional filter for large HA installations
    let filter_lc = snap.sensor_filter.trim().to_lowercase();
    let mut sensor_options = vec![UiSelectOption {
        id: String::new(),
        label: "None (manual mic privacy only)".into(),
    }];
    let selected_sensor = snap.config.door_entity.clone().unwrap_or_default();
    let mut found_selected = selected_sensor.is_empty();
    for entity in snap.door_sensors {
        let is_selected = entity.entity_id == selected_sensor;
        if is_selected {
            found_selected = true;
        }
        if !is_selected
            && !filter_lc.is_empty()
            && !entity.entity_id.to_lowercase().contains(&filter_lc)
            && !entity.name().to_lowercase().contains(&filter_lc)
        {
            continue;
        }
        sensor_options.push(UiSelectOption {
            id: entity.entity_id.clone(),
            label: format!("{} ({})", entity.name(), entity.entity_id),
        });
    }
    if !found_selected {
        sensor_options.push(UiSelectOption {
            id: selected_sensor.clone(),
            label: selected_sensor.clone(),
        });
    }

    nodes.push(UiNode::SectionLabel {
        title: "Door Sensor & Focus".into(),
    });
    nodes.push(UiNode::TextInput {
        id: "sensor_filter".into(),
        label: "Filter door sensors".into(),
        value: snap.sensor_filter.to_owned(),
        placeholder: "Type to filter HA binary sensors...".into(),
        masked: false,
        submit_label: Some("Filter".into()),
    });
    nodes.push(UiNode::Select {
        id: "door_entity".into(),
        label: format!(
            "Home Assistant door sensor ({} shown)",
            sensor_options.len().saturating_sub(1)
        ),
        options: sensor_options,
        selected: selected_sensor,
    });

    // Focus target selector
    let mut focus_options = vec![UiSelectOption {
        id: String::new(),
        label: "None (do not switch window)".into(),
    }];
    let selected_focus = snap
        .config
        .focus_on_open
        .as_ref()
        .map(target_id)
        .unwrap_or_default();
    let mut found_focus = selected_focus.is_empty();
    for target in snap.focus_targets {
        let tid = target_id(target);
        if tid == selected_focus {
            found_focus = true;
        }
        focus_options.push(UiSelectOption {
            id: tid,
            label: format!("{} — {}", target.label(), target.detail()),
        });
    }
    if !found_focus && let Some(ref cur) = snap.config.focus_on_open {
        focus_options.push(UiSelectOption {
            id: selected_focus.clone(),
            label: format!("{} — {}", cur.label(), cur.detail()),
        });
    }
    nodes.push(UiNode::Select {
        id: "focus_on_open".into(),
        label: "Focus window / display when door opens".into(),
        options: focus_options,
        selected: selected_focus,
    });

    nodes.push(UiNode::ButtonRow {
        buttons: vec![
            UiButton {
                id: "refresh_sensors".into(),
                label: "Refresh door sensors".into(),
                kind: UiButtonKind::Secondary,
                disabled: !snap.creds.configured(),
            },
            UiButton {
                id: "refresh_targets".into(),
                label: "Refresh windows".into(),
                kind: UiButtonKind::Secondary,
                disabled: false,
            },
        ],
    });

    nodes.push(UiNode::SectionLabel {
        title: "Global Shortcut".into(),
    });
    nodes.push(UiNode::TextInput {
        id: "hotkey".into(),
        label: "Mic mute toggle shortcut (leave empty to disable)".into(),
        value: snap.config.hotkey.clone(),
        placeholder: "Ctrl+Shift+M".into(),
        masked: false,
        submit_label: Some("Save".into()),
    });

    nodes.push(UiNode::ToggleGroup {
        title: "Notifications".into(),
        items: vec![
            UiToggleItem {
                id: "notifications".into(),
                label: "Door privacy events".into(),
                subtitle: "Notify when door opens (mic muted) or closes (mic restored)".into(),
                checked: snap.config.notifications,
            },
            UiToggleItem {
                id: "notify_shortcut".into(),
                label: "Global shortcut mic triggers".into(),
                subtitle: "Notify when the mic mute shortcut toggles microphones".into(),
                checked: snap.config.notify_shortcut,
            },
            UiToggleItem {
                id: "notify_ha".into(),
                label: "Home Assistant mic triggers".into(),
                subtitle: "Notify when Home Assistant mutes or unmutes microphones".into(),
                checked: snap.config.notify_ha,
            },
        ],
    });

    nodes.push(UiNode::ToggleGroup {
        title: "Home Assistant Entities".into(),
        items: vec![
            UiToggleItem {
                id: "expose_mic_switch".into(),
                label: "Microphone switch".into(),
                subtitle: "Expose mute/unmute switch in Home Assistant".into(),
                checked: snap.config.expose_mic_switch,
            },
            UiToggleItem {
                id: "expose_door_switch".into(),
                label: "Door Privacy switch".into(),
                subtitle: "Expose door privacy enable/disable switch in Home Assistant".into(),
                checked: snap.config.expose_door_switch,
            },
            UiToggleItem {
                id: "expose_status_sensor".into(),
                label: "Door Privacy Status sensor".into(),
                subtitle: "Expose live privacy status text sensor in Home Assistant".into(),
                checked: snap.config.expose_status_sensor,
            },
            UiToggleItem {
                id: "expose_plugin_switch".into(),
                label: "Plugin enable switch".into(),
                subtitle: "Expose Hexa-MicPrivacy on/off switch in Home Assistant".into(),
                checked: snap.config.expose_plugin_switch,
            },
        ],
    });

    nodes.push(UiNode::ToggleGroup {
        title: "Menu Bar / System Tray".into(),
        items: vec![
            UiToggleItem {
                id: "show_tray_item".into(),
                label: "Show mic mute toggle in tray menu".into(),
                subtitle: "Adds a one-click Mute / Unmute microphone row to the tray menu".into(),
                checked: snap.config.show_tray_item,
            },
            UiToggleItem {
                id: "show_tray_icon_state".into(),
                label: "Show mic mute state on tray icon".into(),
                subtitle: "Changes the tray icon when microphones are muted or have an error"
                    .into(),
                checked: snap.config.show_tray_icon_state,
            },
        ],
    });

    UiDocument {
        hide_host_header: false,
        sticky_top: Vec::new(),
        nodes,
    }
}
