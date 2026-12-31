use crate::{
    config::PluginConfig,
    focus_target::Target as FocusTarget,
    ha::{DoorState, HaCredentials, HaEntity, HaStatus},
    privacy::MicState,
    protocol::{
        PluginTrayItem, Tone, TrayIconState, UiButton, UiButtonKind, UiDocument, UiListItem,
        UiNode, UiSegment, UiSelectOption, UiToggleItem,
    },
};

const SENSOR_FILTER_THRESHOLD: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewTab {
    #[default]
    Privacy,
    Settings,
}

pub struct UiSnapshot<'a> {
    pub tab: ViewTab,
    pub door_setup_expanded: bool,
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
        if snap.door_state == DoorState::Closed {
            (
                "Restoring".into(),
                Tone::Accent,
                format!(
                    "Door closed — restoring in {}s",
                    snap.config.door_release_delay_secs
                ),
            )
        } else {
            (
                "Locked".into(),
                Tone::Warn,
                "Door open — microphones muted".into(),
            )
        }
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
    let can_toggle = !snap.locked
        || snap.door_state == DoorState::Closed
        || (snap.config.allow_mic_override && snap.door_state == DoorState::Open);
    let label = if snap.locked && snap.door_state == DoorState::Closed {
        "Unmute now (door closed)".to_owned()
    } else if snap.locked {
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

fn btn(id: &str, label: &str, kind: UiButtonKind, disabled: bool) -> UiButton {
    UiButton {
        id: id.into(),
        label: label.into(),
        kind,
        disabled,
    }
}

fn toolbar_meta(snap: &UiSnapshot<'_>, badge: &str) -> String {
    if snap.locked {
        if snap.door_state == DoorState::Closed {
            "Restoring · Door closed".into()
        } else {
            "Locked · Door open".into()
        }
    } else if snap.mic == MicState::Muted {
        if snap.config.door_protection {
            format!("Muted · {badge}")
        } else {
            "Muted".into()
        }
    } else if snap.mic == MicState::Error {
        "Mic error".into()
    } else if !snap.config.door_protection {
        "Mic on · Manual".into()
    } else {
        format!("Mic on · {badge}")
    }
}

fn door_setup_meta(snap: &UiSnapshot<'_>) -> String {
    let sensor = snap.config.door_entity.as_deref().map(|eid| {
        snap.door_sensors
            .iter()
            .find(|e| e.entity_id == eid)
            .map(|e| e.name().to_owned())
            .unwrap_or_else(|| eid.to_owned())
    });
    let focus = snap.config.focus_on_open.as_ref().map(|t| t.label());
    match (sensor, focus) {
        (Some(s), Some(f)) => format!("{s} · {f}"),
        (Some(s), None) => s,
        (None, Some(f)) => format!("No sensor · {f}"),
        (None, None) => "Not configured".into(),
    }
}

pub fn build_ui(snap: &UiSnapshot<'_>) -> UiDocument {
    let (badge, tone, detail) = status_summary(snap);

    let toggle_label = if snap.mic == MicState::Muted || snap.locked {
        "Unmute Mic"
    } else {
        "Mute Mic"
    };
    let can_toggle = !snap.locked
        || snap.door_state == DoorState::Closed
        || (snap.config.allow_mic_override && snap.door_state == DoorState::Open);
    let toggle_kind = if snap.mic == MicState::Muted || snap.locked {
        UiButtonKind::Primary
    } else {
        UiButtonKind::Secondary
    };

    let sticky_top = vec![UiNode::Toolbar {
        segments: vec![
            UiSegment {
                id: "tab:privacy".into(),
                label: "Privacy".into(),
                active: snap.tab == ViewTab::Privacy,
            },
            UiSegment {
                id: "tab:settings".into(),
                label: "Settings".into(),
                active: snap.tab == ViewTab::Settings,
            },
        ],
        meta: toolbar_meta(snap, &badge),
        actions: vec![btn("toggle_mic", toggle_label, toggle_kind, !can_toggle)],
    }];

    let mut nodes = Vec::new();

    // Only surface banners for active alerts, errors, or transient feedback — never idle state.
    if snap.locked {
        let delay = snap.config.door_release_delay_secs;
        let (title, lock_detail) = if snap.door_state == DoorState::Closed {
            (
                "Door closed — restoring microphones",
                format!(
                    "Microphones restore after {delay}s delay — click Unmute Mic to restore now."
                ),
            )
        } else if snap.config.allow_mic_override {
            (
                "Microphones locked for privacy",
                "Door is open — use Unmute Mic to override until the door closes.".into(),
            )
        } else if delay == 0 {
            (
                "Microphones locked for privacy",
                "Door is open — microphones restore immediately after the door closes.".into(),
            )
        } else {
            (
                "Microphones locked for privacy",
                format!("Door is open — microphones restore {delay}s after the door closes."),
            )
        };
        nodes.push(UiNode::Banner {
            tone: if snap.door_state == DoorState::Closed {
                Tone::Accent
            } else {
                Tone::Warn
            },
            title: title.into(),
            detail: lock_detail,
            actions: Vec::new(),
        });
    } else if snap.mic == MicState::Error {
        nodes.push(UiNode::Banner {
            tone: Tone::Error,
            title: "Microphone control error".into(),
            detail: "Check OS microphone permissions or audio input devices.".into(),
            actions: Vec::new(),
        });
    } else if matches!(tone, Tone::Warn | Tone::Error) {
        nodes.push(UiNode::Banner {
            tone,
            title: badge,
            detail,
            actions: Vec::new(),
        });
    }

    if let Some(err) = snap.hotkey_error {
        nodes.push(UiNode::Banner {
            tone: Tone::Error,
            title: "Shortcut error".into(),
            detail: err.to_owned(),
            actions: Vec::new(),
        });
    }

    if let Some((ntone, msg)) = snap.notice {
        nodes.push(UiNode::Banner {
            tone: ntone,
            title: msg.to_owned(),
            detail: String::new(),
            actions: vec![btn(
                "dismiss_notice",
                "Dismiss",
                UiButtonKind::Secondary,
                false,
            )],
        });
    }

    match snap.tab {
        ViewTab::Privacy => build_privacy_tab(&mut nodes, snap),
        ViewTab::Settings => build_settings_tab(&mut nodes, snap),
    }

    UiDocument {
        hide_host_header: false,
        sticky_top,
        nodes,
    }
}

fn build_privacy_tab(nodes: &mut Vec<UiNode>, snap: &UiSnapshot<'_>) {
    let hotkey = snap.config.hotkey.trim();
    let has_hotkey = !hotkey.is_empty();
    let (badge, badge_tone) = if !has_hotkey {
        (None, None)
    } else if snap.hotkey_error.is_some() {
        (Some("Error".into()), Some(Tone::Error))
    } else {
        (Some("Active".into()), Some(Tone::Ok))
    };

    let mut shortcut_actions = vec![btn(
        "record_hotkey",
        if has_hotkey { "Change" } else { "Record" },
        UiButtonKind::Secondary,
        false,
    )];
    if has_hotkey {
        shortcut_actions.push(btn("clear_hotkey", "Clear", UiButtonKind::Secondary, false));
    }

    nodes.push(UiNode::List {
        id: "shortcut_list".into(),
        title: "Shortcut".into(),
        header_action: None,
        selectable: false,
        selected: None,
        empty_text: String::new(),
        empty_detail: String::new(),
        compact: false,
        items: vec![UiListItem {
            id: "toggle_mic_hotkey".into(),
            title: if has_hotkey {
                hotkey.to_owned()
            } else {
                "No shortcut set".into()
            },
            subtitle: "Toggle microphone mute from any app".into(),
            badge,
            badge_tone,
            badge_action_id: None,
            favorite: false,
            action_id: None,
            action_label: None,
            actions: shortcut_actions,
            context_actions: Vec::new(),
        }],
        footer_left: Vec::new(),
        footer_right: Vec::new(),
    });

    let delay_subtitle = if snap.config.door_release_delay_secs == 0 {
        "Locks all inputs while open and restores immediately after closing".into()
    } else {
        format!(
            "Locks all inputs while open and restores {}s after closing",
            snap.config.door_release_delay_secs
        )
    };
    let mut door_items = vec![UiToggleItem {
        id: "door_protection".into(),
        label: "Auto-mute when door opens".into(),
        subtitle: delay_subtitle,
        checked: snap.config.door_protection,
    }];
    if snap.config.door_protection {
        door_items.push(UiToggleItem {
            id: "allow_mic_override".into(),
            label: "Allow manual unmute while door is open".into(),
            subtitle: "Override the privacy lock until the door closes".into(),
            checked: snap.config.allow_mic_override,
        });
        door_items.push(UiToggleItem {
            id: "restore_focus_on_close".into(),
            label: "Restore previous window on close".into(),
            subtitle: "Return focus to your prior window when the door closes".into(),
            checked: snap.config.restore_focus_on_close,
        });
    }

    nodes.push(UiNode::ToggleGroup {
        title: "Door Privacy".into(),
        items: door_items,
    });

    // Door sensor & window focus configuration inside a clean collapsible disclosure.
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

    let mut setup_children = Vec::new();
    if snap.door_sensors.len() > SENSOR_FILTER_THRESHOLD || !snap.sensor_filter.is_empty() {
        setup_children.push(UiNode::TextInput {
            id: "sensor_filter".into(),
            label: "Filter door sensors".into(),
            value: snap.sensor_filter.to_owned(),
            placeholder: "Filter HA binary sensors...".into(),
            masked: false,
            submit_label: Some("Filter".into()),
        });
    }
    let sensor_count = sensor_options.len().saturating_sub(1);
    let sensor_label = if snap.door_sensors.is_empty() {
        "Home Assistant door sensor".into()
    } else {
        format!("Home Assistant door sensor ({sensor_count})")
    };
    setup_children.push(UiNode::Select {
        id: "door_entity".into(),
        label: sensor_label,
        options: sensor_options,
        selected: selected_sensor,
    });
    setup_children.push(UiNode::Select {
        id: "focus_on_open".into(),
        label: "Focus window when door opens".into(),
        options: focus_options,
        selected: selected_focus,
    });
    setup_children.push(UiNode::ButtonRow {
        buttons: vec![
            btn(
                "refresh_sensors",
                "Refresh sensors",
                UiButtonKind::Secondary,
                !snap.creds.configured(),
            ),
            btn(
                "refresh_targets",
                "Refresh windows",
                UiButtonKind::Secondary,
                false,
            ),
        ],
    });

    nodes.push(UiNode::Disclosure {
        id: "toggle_door_setup".into(),
        title: "Door Sensor & Window Focus".into(),
        meta: door_setup_meta(snap),
        expanded: snap.door_setup_expanded,
        children: setup_children,
    });
}

fn build_settings_tab(nodes: &mut Vec<UiNode>, snap: &UiSnapshot<'_>) {
    nodes.push(UiNode::SectionLabel {
        title: "Door Privacy".into(),
    });
    nodes.push(UiNode::TextInput {
        id: "door_release_delay_secs".into(),
        label: "Unmute delay after door closes (seconds)".into(),
        value: snap.config.door_release_delay_secs.to_string(),
        placeholder: "0–60 seconds (default 3)".into(),
        masked: false,
        submit_label: Some("Save".into()),
    });

    nodes.push(UiNode::ToggleGroup {
        title: "Notifications".into(),
        items: vec![
            UiToggleItem {
                id: "notifications".into(),
                label: "Door privacy events".into(),
                subtitle: "Notify when door opens or closes".into(),
                checked: snap.config.notifications,
            },
            UiToggleItem {
                id: "notify_shortcut".into(),
                label: "Shortcut triggers".into(),
                subtitle: "Notify when the microphone shortcut toggles mute".into(),
                checked: snap.config.notify_shortcut,
            },
            UiToggleItem {
                id: "notify_ha".into(),
                label: "Home Assistant triggers".into(),
                subtitle: "Notify when Home Assistant changes mute state".into(),
                checked: snap.config.notify_ha,
            },
        ],
    });

    nodes.push(UiNode::ToggleGroup {
        title: "Menu Bar / System Tray".into(),
        items: vec![
            UiToggleItem {
                id: "show_tray_item".into(),
                label: "Show mic toggle in tray menu".into(),
                subtitle: "Adds a one-click Mute / Unmute row to the tray menu".into(),
                checked: snap.config.show_tray_item,
            },
            UiToggleItem {
                id: "show_tray_icon_state".into(),
                label: "Reflect mute state on tray icon".into(),
                subtitle: "Updates the tray icon when muted or on error".into(),
                checked: snap.config.show_tray_icon_state,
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
                label: "Door privacy switch".into(),
                subtitle: "Expose auto-mute enable switch in Home Assistant".into(),
                checked: snap.config.expose_door_switch,
            },
            UiToggleItem {
                id: "expose_status_sensor".into(),
                label: "Privacy status sensor".into(),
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
}
