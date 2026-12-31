//! Declarative Operate-mode `UiDocument` and tray menu builder for Hexa-KVM.
use crate::{
    config::{ClipboardMode, DeviceRole, KvmConfig, PeerConfig, ReturnEdge, ScreenEdge},
    discovery::{DiscoveredDevice, local_lan_ipv4s},
    platform::PermissionStatus,
    protocol::{
        PluginTrayItem, Tone, UiButton, UiButtonKind, UiDocument, UiIcon, UiListItem, UiNode,
        UiSegment, UiSelectOption, UiToggleItem,
    },
};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewTab {
    #[default]
    Overview,
    Settings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerConnState {
    Disabled,
    Connecting,
    Connected {
        remote_name: String,
        remote_os: String,
    },
    Offline,
    AuthFailed,
    Error(String),
}

#[derive(Clone, Debug)]
pub struct PeerDraft {
    pub editing_id: Option<String>,
    pub name: String,
    pub address: String,
    pub edge: ScreenEdge,
    pub fingerprint: Option<String>,
}

pub struct UiSnapshot<'a> {
    pub tab: ViewTab,
    pub advanced_expanded: bool,
    pub config: &'a KvmConfig,
    pub perm: &'a PermissionStatus,
    pub peer_states: &'a HashMap<String, PeerConnState>,
    pub active_peer_id: Option<&'a str>,
    pub discovered: &'a [DiscoveredDevice],
    pub peer_draft: Option<&'a PeerDraft>,
    pub client_listening: bool,
    pub client_error: Option<&'a str>,
    pub connected_host: Option<(&'a str, &'a str)>,
    pub client_receiving: bool,
    pub notice: Option<(Tone, &'a str)>,
    pub hotkey_error: Option<&'a str>,
}

pub fn status_summary(snap: &UiSnapshot<'_>) -> (String, Tone, String) {
    if !snap.config.enabled {
        return (
            "Paused".into(),
            Tone::Neutral,
            format!("{} paused", role_short(snap.config.role)),
        );
    }
    if !snap.perm.ok {
        return ("Permissions".into(), Tone::Warn, snap.perm.message.clone());
    }
    match snap.config.role {
        DeviceRole::Host => {
            if let Some(pid) = snap.active_peer_id {
                let name = peer_display_name(snap.config, pid);
                return (
                    format!("Controlling {name}"),
                    Tone::Accent,
                    format!("Press {} to pause & return", snap.config.release_hotkey),
                );
            }
            let enabled_total = snap.config.peers.iter().filter(|p| p.enabled).count();
            let online = snap
                .config
                .peers
                .iter()
                .filter(|p| {
                    p.enabled
                        && matches!(
                            snap.peer_states.get(&p.id),
                            Some(PeerConnState::Connected { .. })
                        )
                })
                .count();
            let auth_failed = snap.config.peers.iter().any(|p| {
                p.enabled && matches!(snap.peer_states.get(&p.id), Some(PeerConnState::AuthFailed))
            });
            if online > 0 {
                (
                    "Ready".into(),
                    Tone::Ok,
                    format!("Host · {online}/{enabled_total} online"),
                )
            } else if auth_failed {
                (
                    "PIN mismatch".into(),
                    Tone::Error,
                    "Pairing PIN does not match peer".into(),
                )
            } else if enabled_total == 0 {
                (
                    "Setup".into(),
                    Tone::Warn,
                    "Host · Link a client computer".into(),
                )
            } else {
                (
                    "Standby".into(),
                    Tone::Neutral,
                    "Host · Waiting for peers to come online".into(),
                )
            }
        }
        DeviceRole::Client => {
            if let Some(err) = snap.client_error {
                return ("Error".into(), Tone::Error, err.to_owned());
            }
            if snap.client_receiving {
                let host = snap.connected_host.map(|(n, _)| n).unwrap_or("Host");
                return (
                    "Receiving".into(),
                    Tone::Accent,
                    format!("Controlled by {host}"),
                );
            }
            if let Some((name, os)) = snap.connected_host {
                (
                    "Connected".into(),
                    Tone::Ok,
                    format!("Paired with {name} ({os})"),
                )
            } else if snap.client_listening {
                (
                    "Listening".into(),
                    Tone::Ok,
                    format!("Client · Ready on :{}", snap.config.port),
                )
            } else {
                (
                    "Starting".into(),
                    Tone::Accent,
                    "Starting KVM listener".into(),
                )
            }
        }
    }
}

fn toolbar_meta(snap: &UiSnapshot<'_>) -> String {
    if !snap.config.enabled {
        return format!("{} · Paused", role_short(snap.config.role));
    }
    if !snap.perm.ok {
        return "Permission needed".into();
    }
    match snap.config.role {
        DeviceRole::Host => {
            if let Some(pid) = snap.active_peer_id {
                return format!("Controlling {}", peer_display_name(snap.config, pid));
            }
            let online = snap
                .config
                .peers
                .iter()
                .filter(|p| {
                    p.enabled
                        && matches!(
                            snap.peer_states.get(&p.id),
                            Some(PeerConnState::Connected { .. })
                        )
                })
                .count();
            if online > 0 {
                format!("Host · {online} online")
            } else if snap.config.peers.is_empty() {
                "Host · No computers linked".into()
            } else {
                "Host · Standby".into()
            }
        }
        DeviceRole::Client => {
            if snap.client_error.is_some() {
                "Client · Listener error".into()
            } else if snap.client_receiving {
                let host = snap.connected_host.map(|(n, _)| n).unwrap_or("Host");
                format!("Receiving · {host}")
            } else if let Some((name, _)) = snap.connected_host {
                format!("Client · Connected to {name}")
            } else {
                format!("Client · Listening :{}", snap.config.port)
            }
        }
    }
}

pub fn build_document(snap: &UiSnapshot<'_>) -> UiDocument {
    let primary_action = if snap.active_peer_id.is_some() {
        btn(
            "return_control",
            "Return Control",
            UiButtonKind::Primary,
            false,
            None,
        )
    } else {
        btn(
            "toggle_enabled",
            if snap.config.enabled {
                "Pause"
            } else {
                "Enable"
            },
            if snap.config.enabled {
                UiButtonKind::Secondary
            } else {
                UiButtonKind::Primary
            },
            false,
            None,
        )
    };

    let sticky_top = vec![UiNode::Toolbar {
        segments: vec![
            UiSegment {
                id: "tab:overview".into(),
                label: "Overview".into(),
                active: snap.tab == ViewTab::Overview,
            },
            UiSegment {
                id: "tab:settings".into(),
                label: "Settings".into(),
                active: snap.tab == ViewTab::Settings,
            },
        ],
        meta: toolbar_meta(snap),
        actions: vec![primary_action],
    }];

    let mut nodes = Vec::new();
    push_alert_banners(snap, &mut nodes);

    match snap.tab {
        ViewTab::Overview => build_overview_tab(snap, &mut nodes),
        ViewTab::Settings => build_settings_tab(snap, &mut nodes),
    }

    UiDocument {
        hide_host_header: false,
        sticky_top,
        nodes,
    }
}

fn push_alert_banners(snap: &UiSnapshot<'_>, nodes: &mut Vec<UiNode>) {
    if let Some((tone, msg)) = snap.notice {
        nodes.push(UiNode::Banner {
            tone,
            title: msg.to_owned(),
            detail: String::new(),
            actions: vec![btn(
                "dismiss_notice",
                "Dismiss",
                UiButtonKind::Secondary,
                false,
                None,
            )],
        });
    }

    if !snap.perm.ok {
        let mut actions = Vec::new();
        if snap.perm.settings_url.is_some() {
            actions.push(btn(
                "open_permissions",
                "Open System Settings",
                UiButtonKind::Primary,
                false,
                None,
            ));
        }
        actions.push(btn(
            "recheck_permissions",
            "Re-check",
            UiButtonKind::Secondary,
            false,
            None,
        ));
        nodes.push(UiNode::Banner {
            tone: Tone::Warn,
            title: "Input permission required".into(),
            detail: snap.perm.message.clone(),
            actions,
        });
    }

    if let Some(pid) = snap.active_peer_id {
        let name = peer_display_name(snap.config, pid);
        nodes.push(UiNode::Banner {
            tone: Tone::Accent,
            title: format!("Controlling {name}"),
            detail: format!(
                "Cross back or press {} to pause KVM and return here.",
                snap.config.release_hotkey
            ),
            actions: vec![btn(
                "return_control",
                "Return Control Here",
                UiButtonKind::Primary,
                false,
                None,
            )],
        });
    }

    if snap.config.enabled && snap.config.role == DeviceRole::Host {
        if let Some(peer) = snap.config.peers.iter().find(|p| {
            p.enabled && matches!(snap.peer_states.get(&p.id), Some(PeerConnState::AuthFailed))
        }) {
            nodes.push(UiNode::Banner {
                tone: Tone::Error,
                title: format!("Pairing PIN mismatch with {}", peer.name),
                detail: "Enter the same Pairing PIN in Settings on both computers.".into(),
                actions: vec![btn(
                    "tab:settings",
                    "Open Settings",
                    UiButtonKind::Primary,
                    false,
                    None,
                )],
            });
        } else if let Some(peer) = snap.config.peers.iter().find(|p| {
            p.enabled
                && !matches!(
                    snap.peer_states.get(&p.id),
                    Some(PeerConnState::Connected { .. })
                )
                && peer_discovered_as_host(p, snap.discovered)
        }) {
            nodes.push(UiNode::Banner {
                tone: Tone::Warn,
                title: format!("{} is currently set to Host mode", peer.name),
                detail: format!(
                    "Open Hexa-KVM on {} and set This Computer to Client (Receive Remote Input).",
                    peer.name
                ),
                actions: Vec::new(),
            });
        }
    }

    if snap.config.enabled
        && snap.config.role == DeviceRole::Client
        && let Some(err) = snap.client_error
    {
        nodes.push(UiNode::Banner {
            tone: Tone::Error,
            title: "KVM listener unavailable".into(),
            detail: err.to_owned(),
            actions: vec![btn(
                "retry_runtime",
                "Retry",
                UiButtonKind::Primary,
                false,
                None,
            )],
        });
    }
}

fn build_overview_tab(snap: &UiSnapshot<'_>, nodes: &mut Vec<UiNode>) {
    nodes.push(UiNode::Select {
        id: "role".into(),
        label: "This Computer".into(),
        options: vec![
            UiSelectOption {
                id: DeviceRole::Host.as_str().into(),
                label: DeviceRole::Host.label().into(),
            },
            UiSelectOption {
                id: DeviceRole::Client.as_str().into(),
                label: DeviceRole::Client.label().into(),
            },
        ],
        selected: snap.config.role.as_str().into(),
    });

    match snap.config.role {
        DeviceRole::Host => build_host_overview(snap, nodes),
        DeviceRole::Client => build_client_overview(snap, nodes),
    }
}

fn build_host_overview(snap: &UiSnapshot<'_>, nodes: &mut Vec<UiNode>) {
    if let Some(draft) = snap.peer_draft {
        nodes.push(UiNode::SectionLabel {
            title: if draft.editing_id.is_some() {
                "Edit Linked Computer".into()
            } else {
                "Link Client Computer".into()
            },
        });
        nodes.push(UiNode::TextInput {
            id: "draft_name".into(),
            label: "Computer Name".into(),
            value: draft.name.clone(),
            placeholder: "e.g. Windows Desktop".into(),
            masked: false,
            submit_label: None,
        });
        nodes.push(UiNode::TextInput {
            id: "draft_address".into(),
            label: "LAN Address (IP or IP:Port)".into(),
            value: draft.address.clone(),
            placeholder: "192.168.0.152:4242".into(),
            masked: false,
            submit_label: None,
        });
        nodes.push(UiNode::Select {
            id: "draft_edge".into(),
            label: "Cross Screen Edge".into(),
            options: ScreenEdge::ALL
                .into_iter()
                .map(|e| UiSelectOption {
                    id: e.as_str().into(),
                    label: edge_option_label(e).into(),
                })
                .collect(),
            selected: draft.edge.as_str().into(),
        });
        nodes.push(UiNode::ButtonRow {
            buttons: vec![
                btn(
                    "draft_save",
                    "Save Computer",
                    UiButtonKind::Primary,
                    false,
                    None,
                ),
                btn(
                    "draft_cancel",
                    "Cancel",
                    UiButtonKind::Secondary,
                    false,
                    None,
                ),
            ],
        });
        return;
    }

    let peer_items: Vec<UiListItem> = snap
        .config
        .peers
        .iter()
        .map(|peer| {
            peer_list_item(
                peer,
                snap.config.enabled,
                snap.peer_states.get(&peer.id),
                snap.active_peer_id,
                peer_discovered_as_host(peer, snap.discovered),
            )
        })
        .collect();

    let mut footer_left = vec![btn(
        "add_peer",
        "Add Manually",
        UiButtonKind::Secondary,
        false,
        Some(UiIcon::Plus),
    )];
    let any_connected = snap
        .peer_states
        .values()
        .any(|s| matches!(s, PeerConnState::Connected { .. }));
    if snap.config.clipboard_mode != ClipboardMode::Off {
        footer_left.push(btn(
            "sync_clipboard",
            "Sync Clipboard",
            UiButtonKind::Secondary,
            !any_connected,
            Some(UiIcon::Copy),
        ));
    }

    let left_col = vec![UiNode::List {
        id: "peers".into(),
        title: "Linked Computers".into(),
        header_action: None,
        selectable: false,
        selected: None,
        empty_text: "No computers linked yet".into(),
        empty_detail: "Pick a nearby computer on the right or add an IP address manually.".into(),
        compact: false,
        items: peer_items,
        footer_left,
        footer_right: Vec::new(),
    }];

    // Show unlinked LAN devices on the right so adding a peer is one click without visual clutter.
    let unlinked: Vec<&DiscoveredDevice> = snap
        .discovered
        .iter()
        .filter(|d| !is_device_linked(d, &snap.config.peers))
        .collect();

    let disc_items: Vec<UiListItem> = unlinked
        .into_iter()
        .map(|d| {
            let addr = format!("{}:{}", d.ip, d.port);
            UiListItem {
                id: format!("disc:{}", d.fingerprint),
                title: d.name.clone(),
                subtitle: format!("{} · {}", d.os, addr),
                badge: Some(role_short(d.role).into()),
                badge_tone: Some(if d.role == DeviceRole::Client {
                    Tone::Ok
                } else {
                    Tone::Neutral
                }),
                badge_action_id: None,
                favorite: false,
                action_id: Some(format!("add_disc:{}", d.fingerprint)),
                action_label: Some("Link".into()),
                actions: Vec::new(),
                context_actions: Vec::new(),
            }
        })
        .collect();

    let right_col = vec![UiNode::List {
        id: "discovered".into(),
        title: "Nearby on LAN".into(),
        header_action: Some(btn(
            "scan_lan",
            "Scan",
            UiButtonKind::Secondary,
            false,
            None,
        )),
        selectable: false,
        selected: None,
        empty_text: "All nearby devices linked".into(),
        empty_detail: "Devices running Hexa-KVM on this network appear here automatically.".into(),
        compact: true,
        items: disc_items,
        footer_left: Vec::new(),
        footer_right: Vec::new(),
    }];

    nodes.push(UiNode::Columns {
        left: left_col,
        right: right_col,
        split_pct: 58,
    });
}

fn peer_list_item(
    peer: &PeerConfig,
    kvm_enabled: bool,
    state: Option<&PeerConnState>,
    active_peer_id: Option<&str>,
    is_host_mode: bool,
) -> UiListItem {
    let is_active = active_peer_id == Some(peer.id.as_str());
    let (badge, tone, detail) = if !peer.enabled {
        ("Disabled".to_owned(), Tone::Neutral, "Disabled".to_owned())
    } else if !kvm_enabled {
        (
            peer.edge.label().to_owned(),
            Tone::Neutral,
            "Paused".to_owned(),
        )
    } else if is_active {
        (
            "Active".to_owned(),
            Tone::Accent,
            "Receiving mouse & keyboard".to_owned(),
        )
    } else if is_host_mode {
        (
            "Host Mode".to_owned(),
            Tone::Warn,
            "Switch peer to Client mode".to_owned(),
        )
    } else {
        match state {
            Some(PeerConnState::Connected { remote_os, .. }) => (
                "Connected".to_owned(),
                Tone::Ok,
                format!("Ready ({remote_os})"),
            ),
            Some(PeerConnState::AuthFailed) => (
                "PIN Error".to_owned(),
                Tone::Error,
                "Pairing PIN mismatch".to_owned(),
            ),
            Some(PeerConnState::Offline) => (
                "Offline".to_owned(),
                Tone::Neutral,
                "Offline · Auto-reconnecting".to_owned(),
            ),
            Some(PeerConnState::Error(msg)) => ("Retry".to_owned(), Tone::Warn, msg.clone()),
            _ => (
                "Connecting".to_owned(),
                Tone::Neutral,
                "Connecting...".to_owned(),
            ),
        }
    };

    let can_jump =
        kvm_enabled && peer.enabled && matches!(state, Some(PeerConnState::Connected { .. }));
    let mut actions = Vec::new();
    if can_jump {
        actions.push(btn(
            &format!("jump:{}", peer.id),
            if is_active { "Return" } else { "Switch" },
            if is_active {
                UiButtonKind::Primary
            } else {
                UiButtonKind::Secondary
            },
            false,
            Some(UiIcon::Play),
        ));
    }
    actions.push(btn(
        &format!("edit:{}", peer.id),
        "",
        UiButtonKind::Secondary,
        false,
        Some(UiIcon::Edit),
    ));

    let mut context_actions = vec![
        btn(
            &format!("edge_cycle:{}", peer.id),
            "Cycle Screen Edge",
            UiButtonKind::Secondary,
            false,
            None,
        ),
        btn(
            &format!("toggle_peer:{}", peer.id),
            if peer.enabled {
                "Disable Peer"
            } else {
                "Enable Peer"
            },
            UiButtonKind::Secondary,
            false,
            None,
        ),
    ];
    if kvm_enabled && peer.enabled && !can_jump {
        context_actions.push(btn(
            &format!("reconnect:{}", peer.id),
            "Reconnect Now",
            UiButtonKind::Secondary,
            false,
            None,
        ));
    }
    context_actions.push(btn(
        &format!("remove:{}", peer.id),
        "Remove",
        UiButtonKind::Danger,
        false,
        Some(UiIcon::Trash),
    ));

    UiListItem {
        id: peer.id.clone(),
        title: peer.name.clone(),
        subtitle: format!("{} · {}", peer.edge.edge_label(), detail),
        badge: Some(badge),
        badge_tone: Some(tone),
        badge_action_id: Some(format!("toggle_peer:{}", peer.id)),
        favorite: false,
        action_id: None,
        action_label: None,
        actions,
        context_actions,
    }
}

fn build_client_overview(snap: &UiSnapshot<'_>, nodes: &mut Vec<UiNode>) {
    let (conn_title, conn_sub, conn_badge, conn_tone) = if !snap.config.enabled {
        (
            "KVM Paused".to_owned(),
            "Click Enable above to accept mouse & keyboard from your Host PC.".to_owned(),
            "Paused".to_owned(),
            Tone::Neutral,
        )
    } else if snap.client_receiving {
        let host = snap.connected_host.map(|(n, _)| n).unwrap_or("Host PC");
        (
            format!("Controlled by {host}"),
            "Move back across the return edge to hand control back.".to_owned(),
            "Active".to_owned(),
            Tone::Accent,
        )
    } else if let Some((name, os)) = snap.connected_host {
        (
            format!("Connected to {name}"),
            format!("Paired over encrypted LAN ({os}) · Auto-reconnects on reboot."),
            "Connected".to_owned(),
            Tone::Ok,
        )
    } else if snap.client_listening {
        (
            "Waiting for Host".to_owned(),
            format!(
                "Listening on port {} · Connects automatically when Host is online.",
                snap.config.port
            ),
            "Ready".to_owned(),
            Tone::Ok,
        )
    } else {
        (
            "Starting listener...".to_owned(),
            "Preparing encrypted KVM endpoint.".to_owned(),
            "Starting".to_owned(),
            Tone::Neutral,
        )
    };

    let mut footer_left = Vec::new();
    if snap.config.clipboard_mode != ClipboardMode::Off {
        footer_left.push(btn(
            "sync_clipboard",
            "Sync Clipboard to Host",
            UiButtonKind::Secondary,
            snap.connected_host.is_none(),
            Some(UiIcon::Copy),
        ));
    }

    let left_col = vec![
        UiNode::List {
            id: "client_status".into(),
            title: "Host Connection".into(),
            header_action: None,
            selectable: false,
            selected: None,
            empty_text: String::new(),
            empty_detail: String::new(),
            compact: false,
            items: vec![UiListItem {
                id: "host_conn".into(),
                title: conn_title,
                subtitle: conn_sub,
                badge: Some(conn_badge),
                badge_tone: Some(conn_tone),
                badge_action_id: None,
                favorite: false,
                action_id: None,
                action_label: None,
                actions: Vec::new(),
                context_actions: Vec::new(),
            }],
            footer_left,
            footer_right: Vec::new(),
        },
        UiNode::Select {
            id: "client_return_edge".into(),
            label: "Edge to Return to Host".into(),
            options: vec![
                UiSelectOption {
                    id: ReturnEdge::Auto.as_str().into(),
                    label: "Auto (Opposite of Host Edge)".into(),
                },
                UiSelectOption {
                    id: ReturnEdge::Left.as_str().into(),
                    label: edge_option_label(ScreenEdge::Left).into(),
                },
                UiSelectOption {
                    id: ReturnEdge::Right.as_str().into(),
                    label: edge_option_label(ScreenEdge::Right).into(),
                },
                UiSelectOption {
                    id: ReturnEdge::Top.as_str().into(),
                    label: edge_option_label(ScreenEdge::Top).into(),
                },
                UiSelectOption {
                    id: ReturnEdge::Bottom.as_str().into(),
                    label: edge_option_label(ScreenEdge::Bottom).into(),
                },
            ],
            selected: snap.config.client_return_edge.as_str().into(),
        },
    ];

    let ips = local_lan_ipv4s();
    let addr_display = ips
        .first()
        .map(|ip| format!("{ip}:{}", snap.config.port))
        .unwrap_or_else(|| format!("0.0.0.0:{}", snap.config.port));

    let right_col = vec![
        UiNode::SectionLabel {
            title: "Pairing Details".into(),
        },
        UiNode::CopyLink {
            label: "This PC Address".into(),
            url: addr_display,
        },
        UiNode::CopyLink {
            label: "Pairing PIN".into(),
            url: snap.config.pairing_secret.clone(),
        },
    ];

    nodes.push(UiNode::Columns {
        left: left_col,
        right: right_col,
        split_pct: 58,
    });
}

fn build_settings_tab(snap: &UiSnapshot<'_>, nodes: &mut Vec<UiNode>) {
    nodes.push(UiNode::ToggleGroup {
        title: "Input & Clipboard".into(),
        items: vec![
            UiToggleItem {
                id: "clipboard_enabled".into(),
                label: "Share Clipboard".into(),
                subtitle: "Sync copied text between Host and Client computers".into(),
                checked: snap.config.clipboard_mode != ClipboardMode::Off,
            },
            UiToggleItem {
                id: "swap_cmd_ctrl".into(),
                label: "Swap Cmd / Ctrl".into(),
                subtitle: "Map Command and Control naturally between macOS and Windows/Linux"
                    .into(),
                checked: snap.config.swap_cmd_ctrl,
            },
        ],
    });

    if snap.config.clipboard_mode != ClipboardMode::Off {
        nodes.push(UiNode::Select {
            id: "clipboard_mode".into(),
            label: "Clipboard Sync Trigger".into(),
            options: vec![
                UiSelectOption {
                    id: ClipboardMode::OnSwitch.as_str().into(),
                    label: "On Screen Switch (Recommended)".into(),
                },
                UiSelectOption {
                    id: ClipboardMode::Continuous.as_str().into(),
                    label: "Continuous (Every 1.5s while connected)".into(),
                },
            ],
            selected: snap.config.clipboard_mode.as_str().into(),
        });
    }

    let (hk_badge, hk_tone) = if snap.hotkey_error.is_some() {
        (Some("Warning".into()), Some(Tone::Warn))
    } else {
        (Some("Active".into()), Some(Tone::Ok))
    };
    nodes.push(UiNode::List {
        id: "release_hotkey_list".into(),
        title: "Pause / Resume Shortcut".into(),
        header_action: None,
        selectable: false,
        selected: None,
        empty_text: String::new(),
        empty_detail: String::new(),
        compact: true,
        items: vec![UiListItem {
            id: "release_hotkey_item".into(),
            title: snap.config.release_hotkey.clone(),
            subtitle: snap
                .hotkey_error
                .map(|e| format!("{e} (Ctrl+Alt+Escape failsafe active)"))
                .unwrap_or_else(|| {
                    "Toggle KVM pause/resume from any app (also returns control)".into()
                }),
            badge: hk_badge,
            badge_tone: hk_tone,
            badge_action_id: None,
            favorite: false,
            action_id: None,
            action_label: None,
            actions: vec![btn(
                "record_release_hotkey",
                "Change",
                UiButtonKind::Secondary,
                false,
                None,
            )],
            context_actions: Vec::new(),
        }],
        footer_left: Vec::new(),
        footer_right: Vec::new(),
    });

    nodes.push(UiNode::SectionLabel {
        title: "Pairing & Identity".into(),
    });
    nodes.push(UiNode::TextInput {
        id: "pairing_secret".into(),
        label: "Pairing PIN / Shared Secret".into(),
        value: snap.config.pairing_secret.clone(),
        placeholder: "Must match on both computers".into(),
        masked: true,
        submit_label: Some("Save".into()),
    });
    nodes.push(UiNode::ButtonRow {
        buttons: vec![
            btn(
                "copy_secret",
                "Copy PIN",
                UiButtonKind::Secondary,
                false,
                Some(UiIcon::Copy),
            ),
            btn(
                "regen_secret",
                "Generate New PIN",
                UiButtonKind::Secondary,
                false,
                None,
            ),
        ],
    });
    nodes.push(UiNode::TextInput {
        id: "device_name".into(),
        label: "Device Name".into(),
        value: snap.config.device_name.clone(),
        placeholder: "Desktop".into(),
        masked: false,
        submit_label: Some("Save".into()),
    });

    nodes.push(UiNode::Disclosure {
        id: "advanced_toggle".into(),
        title: "Advanced Network & Tray".into(),
        meta: format!(
            "Port {} · Tray {}",
            snap.config.port,
            if snap.config.show_tray { "on" } else { "off" }
        ),
        expanded: snap.advanced_expanded,
        children: vec![
            UiNode::TextInput {
                id: "port".into(),
                label: "TCP Port".into(),
                value: snap.config.port.to_string(),
                placeholder: "4242".into(),
                masked: false,
                submit_label: Some("Save".into()),
            },
            UiNode::ToggleGroup {
                title: String::new(),
                items: vec![UiToggleItem {
                    id: "show_tray".into(),
                    label: "Show Hexa-KVM in Tray Menu".into(),
                    subtitle: "Quick pause, screen switching, and clipboard sync".into(),
                    checked: snap.config.show_tray,
                }],
            },
        ],
    });
}

pub fn build_tray(snap: &UiSnapshot<'_>) -> Option<PluginTrayItem> {
    if !snap.config.show_tray {
        return None;
    }
    let (badge, _, _) = status_summary(snap);
    let mut children = vec![
        tray_leaf(
            format!("Role: {}", role_short(snap.config.role)),
            false,
            None,
        ),
        tray_leaf(
            if snap.config.enabled {
                "Pause KVM".into()
            } else {
                "Enable KVM".into()
            },
            true,
            Some("toggle_enabled".into()),
        ),
    ];

    if snap.config.role == DeviceRole::Host {
        if snap.active_peer_id.is_some() {
            children.push(tray_leaf(
                "Return Control Here".into(),
                true,
                Some("return_control".into()),
            ));
        }
        let connected_peers: Vec<&PeerConfig> = snap
            .config
            .peers
            .iter()
            .filter(|p| {
                p.enabled
                    && matches!(
                        snap.peer_states.get(&p.id),
                        Some(PeerConnState::Connected { .. })
                    )
            })
            .collect();
        if !connected_peers.is_empty() {
            children.push(tray_sep());
            for peer in connected_peers {
                let active = snap.active_peer_id == Some(peer.id.as_str());
                children.push(tray_leaf(
                    format!(
                        "{}{} ({})",
                        if active { "Active: " } else { "" },
                        peer.name,
                        peer.edge.edge_label()
                    ),
                    true,
                    Some(format!("jump:{}", peer.id)),
                ));
            }
        }
    }

    if snap.config.clipboard_mode != ClipboardMode::Off {
        children.push(tray_sep());
        children.push(tray_leaf(
            "Sync Clipboard Now".into(),
            true,
            Some("sync_clipboard".into()),
        ));
    }

    Some(PluginTrayItem {
        label: format!("Hexa-KVM ({badge})"),
        right_label: None,
        enabled: true,
        action_id: None,
        children,
        separator: false,
        keep_open: false,
    })
}

fn is_device_linked(dev: &DiscoveredDevice, peers: &[PeerConfig]) -> bool {
    let addr = format!("{}:{}", dev.ip, dev.port);
    peers.iter().any(|p| {
        p.fingerprint.as_deref() == Some(dev.fingerprint.as_str())
            || p.normalized_socket_addr() == addr
    })
}

fn peer_discovered_as_host(peer: &PeerConfig, discovered: &[DiscoveredDevice]) -> bool {
    let addr = peer.normalized_socket_addr();
    discovered.iter().any(|d| {
        d.role == DeviceRole::Host
            && (peer.fingerprint.as_deref() == Some(d.fingerprint.as_str())
                || format!("{}:{}", d.ip, d.port) == addr)
    })
}

fn peer_display_name<'a>(cfg: &'a KvmConfig, pid: &str) -> &'a str {
    cfg.peers
        .iter()
        .find(|p| p.id == pid)
        .map(|p| p.name.as_str())
        .unwrap_or("Remote PC")
}

fn edge_option_label(edge: ScreenEdge) -> &'static str {
    match edge {
        ScreenEdge::Left => "Left Edge",
        ScreenEdge::Right => "Right Edge",
        ScreenEdge::Top => "Top Edge",
        ScreenEdge::Bottom => "Bottom Edge",
    }
}

fn role_short(role: DeviceRole) -> &'static str {
    match role {
        DeviceRole::Host => "Host",
        DeviceRole::Client => "Client",
    }
}

fn btn(
    id: &str,
    label: &str,
    kind: UiButtonKind,
    disabled: bool,
    icon: Option<UiIcon>,
) -> UiButton {
    UiButton {
        id: id.into(),
        label: label.into(),
        kind,
        disabled,
        icon,
    }
}

fn tray_leaf(label: String, enabled: bool, action_id: Option<String>) -> PluginTrayItem {
    PluginTrayItem {
        label,
        right_label: None,
        enabled,
        action_id,
        children: Vec::new(),
        separator: false,
        keep_open: false,
    }
}

fn tray_sep() -> PluginTrayItem {
    PluginTrayItem {
        label: String::new(),
        right_label: None,
        enabled: false,
        action_id: None,
        children: Vec::new(),
        separator: true,
        keep_open: false,
    }
}
