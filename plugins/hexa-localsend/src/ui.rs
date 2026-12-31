//! Declarative `UiDocument` builder for `hexa-localsend` (`Transfer` | `Settings` sub-views).
use crate::{
    client::QueuedFile,
    discovery::{Peer, local_lan_ipv4s},
    protocol::{
        DEFAULT_PORT, FileDto, PickerKind, PluginTrayItem, Tone, UiButton, UiButtonKind,
        UiChecklistItem, UiDocument, UiListItem, UiNode, UiSegment, UiToggleItem,
    },
    server::is_text_message,
    storage::{FavoritePeer, Settings},
};
use std::{collections::HashSet, path::PathBuf};

const MAX_VISIBLE_QUEUE_ITEMS: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SubView {
    Transfer,
    Settings,
}

#[derive(Clone, Debug)]
pub struct ActiveProgress {
    pub label: String,
    pub detail: String,
    pub fraction: f32,
    pub cancel_id: String,
}

#[derive(Clone, Debug)]
pub enum RecentKind {
    SavedFolder(PathBuf),
    ReceivedText(String),
    SentInfo,
}

#[derive(Clone, Debug)]
pub struct RecentItem {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub kind: RecentKind,
}

pub struct PendingOfferView<'a> {
    pub sender_alias: &'a str,
    pub sender_ip: &'a str,
    pub files: &'a [FileDto],
    pub selected: &'a HashSet<String>,
}

pub struct UiState<'a> {
    pub subview: SubView,
    pub settings: &'a Settings,
    pub server_listening: bool,
    pub scanning: bool,
    pub status_title: &'a str,
    pub status_detail: &'a str,
    pub notice: Option<(Tone, &'a str)>,
    pub received_clipboard: Option<(&'a str, &'a str)>,
    pub received_folder: Option<(&'a str, &'a std::path::Path)>,
    pub pending_offer: Option<PendingOfferView<'a>>,
    pub progress: Option<&'a ActiveProgress>,
    pub queue: &'a [QueuedFile],
    pub peers: &'a [Peer],
    pub favorites: &'a [FavoritePeer],
    pub selected_peer: Option<&'a str>,
    pub manual_addr: &'a str,
    pub target_pin: &'a str,
    pub show_manual: bool,
    pub show_recent: bool,
    pub recent: &'a [RecentItem],
}

fn btn(id: &str, label: impl Into<String>, kind: UiButtonKind, disabled: bool) -> UiButton {
    UiButton {
        id: id.into(),
        label: label.into(),
        kind,
        disabled,
        picker: None,
    }
}

fn picker_btn(id: &str, label: &str, kind: PickerKind) -> UiButton {
    UiButton {
        id: id.into(),
        label: label.into(),
        kind: UiButtonKind::Secondary,
        disabled: false,
        picker: Some(kind),
    }
}

pub struct TrayPendingView<'a> {
    pub summary: &'a str,
    pub total_bytes: u64,
}

pub struct TrayBuildInput<'a> {
    pub tray_enabled: bool,
    pub scanning: bool,
    pub peers: &'a [Peer],
    pub favorites: &'a [FavoritePeer],
    pub pending_drop: Option<TrayPendingView<'a>>,
    pub progress: Option<&'a ActiveProgress>,
    pub queue_len: usize,
    pub has_received_folder: bool,
}

fn tray_leaf(label: impl Into<String>, enabled: bool, action_id: Option<String>) -> PluginTrayItem {
    PluginTrayItem {
        label: label.into(),
        right_label: None,
        enabled,
        action_id,
        children: Vec::new(),
        separator: false,
        keep_open: false,
    }
}

fn tray_keep_open_leaf(
    label: impl Into<String>,
    enabled: bool,
    action_id: Option<String>,
) -> PluginTrayItem {
    PluginTrayItem {
        label: label.into(),
        right_label: None,
        enabled,
        action_id,
        children: Vec::new(),
        separator: false,
        keep_open: true,
    }
}

fn tray_header(label: impl Into<String>) -> PluginTrayItem {
    tray_leaf(label, false, None)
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

fn tray_submenu(label: impl Into<String>, children: Vec<PluginTrayItem>) -> PluginTrayItem {
    PluginTrayItem {
        label: label.into(),
        right_label: None,
        enabled: true,
        action_id: None,
        children,
        separator: false,
        keep_open: false,
    }
}

pub fn build_tray_items(input: &TrayBuildInput<'_>) -> Vec<PluginTrayItem> {
    const MAX_TRAY_PEERS: usize = 16;

    if !input.tray_enabled {
        return Vec::new();
    }

    let fav_fps: HashSet<&str> = input
        .favorites
        .iter()
        .map(|f| f.fingerprint.as_str())
        .collect();
    let mut ordered_peers: Vec<&Peer> = input.peers.iter().collect();
    ordered_peers.sort_by(|a, b| {
        let a_fav = fav_fps.contains(a.fingerprint.as_str());
        let b_fav = fav_fps.contains(b.fingerprint.as_str());
        b_fav.cmp(&a_fav).then_with(|| a.alias.cmp(&b.alias))
    });
    ordered_peers.truncate(MAX_TRAY_PEERS);

    let peer_label = |p: &Peer| {
        if fav_fps.contains(p.fingerprint.as_str()) {
            format!("★ {}", p.alias)
        } else {
            p.alias.clone()
        }
    };

    // Right after dropping files/folders onto the tray, expand recipients directly at top level
    // so picking who to send to is a single click with no submenu navigation.
    if let Some(pending) = &input.pending_drop {
        let mut items = Vec::new();
        items.push(tray_header(format!(
            "LocalSend · Send {} ({})",
            pending.summary,
            human_bytes(pending.total_bytes)
        )));
        if let Some(prog) = input.progress {
            let pct = (prog.fraction * 100.0).round() as u32;
            items.push(tray_header(format!("  {} ({pct}%)", prog.label)));
            items.push(tray_leaf(
                "  Cancel Transfer",
                true,
                Some("cancel_transfer".into()),
            ));
        } else if ordered_peers.is_empty() {
            items.push(tray_header(if input.scanning {
                "  Scanning for devices..."
            } else {
                "  No nearby devices"
            }));
        } else {
            for peer in &ordered_peers {
                items.push(tray_leaf(
                    format!("  Send to {}", peer_label(peer)),
                    true,
                    Some(format!("tray_drop_send:{}", peer.fingerprint)),
                ));
            }
        }
        items.push(tray_keep_open_leaf(
            if input.scanning {
                "  Refreshing..."
            } else {
                "  Refresh Devices"
            },
            !input.scanning,
            Some("tray_refresh".into()),
        ));
        items.push(tray_leaf(
            "  Cancel Drop",
            true,
            Some("tray_drop_cancel".into()),
        ));
        return items;
    }

    let mut children = Vec::new();
    if let Some(prog) = input.progress {
        let pct = (prog.fraction * 100.0).round() as u32;
        children.push(tray_header(format!("{} ({pct}%)", prog.label)));
        children.push(tray_leaf(
            "Cancel Transfer",
            true,
            Some("cancel_transfer".into()),
        ));
        children.push(tray_sep());
    }

    if ordered_peers.is_empty() {
        children.push(tray_header(if input.scanning {
            "Scanning for devices..."
        } else {
            "Send Clipboard (no devices)"
        }));
    } else {
        children.push(tray_header("Send Clipboard to"));
        for peer in &ordered_peers {
            children.push(tray_leaf(
                peer_label(peer),
                true,
                Some(format!("tray_clip:{}", peer.fingerprint)),
            ));
        }
    }

    if input.queue_len > 0 && !ordered_peers.is_empty() && input.progress.is_none() {
        children.push(tray_sep());
        let queue_peers = ordered_peers
            .iter()
            .map(|peer| {
                tray_leaf(
                    peer_label(peer),
                    true,
                    Some(format!("tray_queue_send:{}", peer.fingerprint)),
                )
            })
            .collect();
        children.push(tray_submenu(
            format!("Send Queued ({})", input.queue_len),
            queue_peers,
        ));
    }

    children.push(tray_sep());
    children.push(tray_leaf(
        if input.has_received_folder {
            "Open Received Folder"
        } else {
            "Open Save Folder"
        },
        true,
        Some("tray_open_folder".into()),
    ));
    children.push(tray_keep_open_leaf(
        if input.scanning {
            "Refreshing..."
        } else {
            "Refresh Devices"
        },
        !input.scanning,
        Some("tray_refresh".into()),
    ));

    let root_label = if input.progress.is_some() {
        "LocalSend (Transferring)"
    } else {
        "LocalSend"
    };
    vec![tray_submenu(root_label, children)]
}

pub fn build_document(st: &UiState<'_>) -> UiDocument {
    let mut nodes = Vec::new();

    let meta = if !st.server_listening {
        "Listener offline".into()
    } else if st.scanning {
        "Scanning LAN...".into()
    } else if !st.settings.receive_enabled {
        format!("Send only · {}", st.settings.alias)
    } else {
        format!("Listening :{} · {}", st.settings.port, st.settings.alias)
    };

    nodes.push(UiNode::Toolbar {
        segments: vec![
            UiSegment {
                id: "view_transfer".into(),
                label: "Transfer".into(),
                active: st.subview == SubView::Transfer,
            },
            UiSegment {
                id: "view_settings".into(),
                label: "Settings".into(),
                active: st.subview == SubView::Settings,
            },
        ],
        meta,
        actions: Vec::new(),
    });

    match st.subview {
        SubView::Transfer => build_transfer(&mut nodes, st),
        SubView::Settings => build_settings(&mut nodes, st),
    }

    UiDocument { nodes }
}

fn build_transfer(nodes: &mut Vec<UiNode>, st: &UiState<'_>) {
    // Only show a status banner for real alerts or transient feedback, not static idle state.
    if !st.server_listening {
        nodes.push(UiNode::Banner {
            tone: Tone::Error,
            title: st.status_title.to_owned(),
            detail: st.status_detail.to_owned(),
            actions: Vec::new(),
        });
    } else if let Some((tone, message)) = st.notice {
        nodes.push(UiNode::Banner {
            tone,
            title: message.to_owned(),
            detail: String::new(),
            actions: vec![btn(
                "dismiss_notice",
                "Dismiss",
                UiButtonKind::Secondary,
                false,
            )],
        });
    }

    if let Some((title, folder)) = st.received_folder {
        nodes.push(UiNode::Banner {
            tone: Tone::Ok,
            title: title.to_owned(),
            detail: folder.to_string_lossy().into_owned(),
            actions: vec![
                btn(
                    "open_latest_received",
                    "Open Folder",
                    UiButtonKind::Primary,
                    false,
                ),
                btn(
                    "dismiss_latest_received",
                    "Dismiss",
                    UiButtonKind::Secondary,
                    false,
                ),
            ],
        });
    }

    if let Some((sender, text)) = st.received_clipboard {
        nodes.push(UiNode::Banner {
            tone: Tone::Ok,
            title: format!("Clipboard text from {sender}"),
            detail: single_line_preview(text, 120),
            actions: vec![
                btn(
                    "copy_latest_clipboard",
                    "Copy Text",
                    UiButtonKind::Primary,
                    false,
                ),
                btn(
                    "dismiss_latest_clipboard",
                    "Dismiss",
                    UiButtonKind::Secondary,
                    false,
                ),
            ],
        });
    }

    // Pending incoming offer (single text message OR multi-item file checklist).
    if let Some(offer) = &st.pending_offer {
        let single_text = (offer.files.len() == 1)
            .then(|| offer.files.first())
            .flatten()
            .filter(|f| is_text_message(f))
            .and_then(|f| f.preview.as_deref());

        if let Some(preview_raw) = single_text {
            nodes.push(UiNode::Banner {
                tone: Tone::Accent,
                title: format!(
                    "Incoming text from {} ({})",
                    offer.sender_alias, offer.sender_ip
                ),
                detail: single_line_preview(preview_raw, 140),
                actions: vec![
                    btn(
                        "accept_and_copy_incoming",
                        "Accept & Copy",
                        UiButtonKind::Primary,
                        false,
                    ),
                    btn("accept_incoming", "Accept", UiButtonKind::Secondary, false),
                    btn("decline_incoming", "Decline", UiButtonKind::Danger, false),
                ],
            });
        } else {
            let total_bytes: u64 = offer.files.iter().map(|f| f.size).sum();
            let count = offer.selected.len();
            nodes.push(UiNode::Banner {
                tone: Tone::Accent,
                title: format!("Incoming from {} ({})", offer.sender_alias, offer.sender_ip),
                detail: format!(
                    "{} item(s), {} total. Uncheck items to skip.",
                    offer.files.len(),
                    human_bytes(total_bytes)
                ),
                actions: vec![
                    btn(
                        "accept_incoming",
                        format!("Accept ({count})"),
                        UiButtonKind::Primary,
                        count == 0,
                    ),
                    btn("decline_incoming", "Decline", UiButtonKind::Danger, false),
                ],
            });
            nodes.push(UiNode::Checklist {
                id: "incoming_files".into(),
                title: "Items to accept".into(),
                items: offer
                    .files
                    .iter()
                    .map(|f| {
                        let (label, meta) = if is_text_message(f)
                            && let Some(prev) = f.preview.as_deref()
                        {
                            (
                                format!("Clipboard text: {}", single_line_preview(prev, 60)),
                                "Text".into(),
                            )
                        } else {
                            (f.file_name.clone(), human_bytes(f.size))
                        };
                        UiChecklistItem {
                            id: f.id.clone(),
                            label,
                            meta,
                            checked: offer.selected.contains(&f.id),
                        }
                    })
                    .collect(),
            });
        }
    }

    if let Some(prog) = st.progress {
        nodes.push(UiNode::Progress {
            label: prog.label.clone(),
            detail: prog.detail.clone(),
            fraction: prog.fraction,
            cancel_action_id: Some(prog.cancel_id.clone()),
        });
    }

    // Left column: cohesive Send card (entire window accepts drag-and-drop).
    let queue_title = if st.queue.is_empty() {
        "Send".into()
    } else {
        let queue_bytes: u64 = st.queue.iter().map(|q| q.size).sum();
        format!("Send ({} · {})", st.queue.len(), human_bytes(queue_bytes))
    };

    let mut queue_items: Vec<UiListItem> = st
        .queue
        .iter()
        .take(MAX_VISIBLE_QUEUE_ITEMS)
        .map(|q| UiListItem {
            id: q.id.clone(),
            title: q.display_name.clone(),
            subtitle: human_bytes(q.size),
            badge: None,
            favorite: false,
            action_id: Some(format!("remove_queue:{}", q.id)),
            action_label: Some("Remove".into()),
            actions: Vec::new(),
        })
        .collect();
    if st.queue.len() > MAX_VISIBLE_QUEUE_ITEMS {
        let extra = &st.queue[MAX_VISIBLE_QUEUE_ITEMS..];
        let extra_bytes: u64 = extra.iter().map(|q| q.size).sum();
        queue_items.push(UiListItem {
            id: "_more".into(),
            title: format!("+ {} more item(s)", extra.len()),
            subtitle: human_bytes(extra_bytes),
            badge: None,
            favorite: false,
            action_id: None,
            action_label: None,
            actions: Vec::new(),
        });
    }

    let has_peer = st.selected_peer.is_some();
    let left_col = vec![UiNode::List {
        id: "queue".into(),
        title: queue_title,
        header_action: (!st.queue.is_empty())
            .then(|| btn("clear_queue", "Clear", UiButtonKind::Secondary, false)),
        selectable: false,
        selected: None,
        empty_text: "Drop files or folders anywhere".into(),
        empty_detail: "Or add files, folders, or clipboard below".into(),
        compact: true,
        items: queue_items,
        footer_left: vec![
            picker_btn("pick_files", "+ Files", PickerKind::Files),
            picker_btn("pick_folder", "+ Folder", PickerKind::Folder),
        ],
        footer_right: vec![
            btn(
                "send_clipboard",
                "Clipboard",
                UiButtonKind::Secondary,
                !has_peer,
            ),
            btn(
                "send_selected",
                if st.queue.is_empty() {
                    "Send".into()
                } else {
                    format!("Send ({})", st.queue.len())
                },
                UiButtonKind::Primary,
                !has_peer || st.queue.is_empty() || st.progress.is_some(),
            ),
        ],
    }];

    // Right column: Nearby discovered devices (equal-height card with inline Refresh).
    let fav_fps: HashSet<&str> = st
        .favorites
        .iter()
        .map(|f| f.fingerprint.as_str())
        .collect();
    let can_quick_send = !st.queue.is_empty() && st.progress.is_none();
    let peer_items: Vec<UiListItem> = st
        .peers
        .iter()
        .map(|p| {
            let is_fav = fav_fps.contains(p.fingerprint.as_str());
            let model = p.device_model.as_deref().unwrap_or("LocalSend");
            let addr = if p.port == DEFAULT_PORT {
                p.ip.to_string()
            } else {
                format!("{}:{}", p.ip, p.port)
            };
            let fav_label = if is_fav { "Unstar" } else { "Star" };
            let (action_id, action_label, actions) = if can_quick_send {
                (
                    None,
                    None,
                    vec![
                        btn(
                            &format!("send_to:{}", p.fingerprint),
                            "Send",
                            UiButtonKind::Primary,
                            false,
                        ),
                        btn(
                            &format!("fav_toggle:{}", p.fingerprint),
                            fav_label,
                            UiButtonKind::Secondary,
                            false,
                        ),
                    ],
                )
            } else {
                (
                    Some(format!("fav_toggle:{}", p.fingerprint)),
                    Some(fav_label.into()),
                    Vec::new(),
                )
            };
            UiListItem {
                id: p.fingerprint.clone(),
                title: p.alias.clone(),
                subtitle: format!("{addr} · {model}"),
                badge: Some(p.protocol.as_str().to_uppercase()),
                favorite: is_fav,
                action_id,
                action_label,
                actions,
            }
        })
        .collect();

    let right_col = vec![UiNode::List {
        id: "peer".into(),
        title: format!("Nearby Devices ({})", peer_items.len()),
        header_action: Some(btn(
            "refresh_peers",
            if st.scanning {
                "Scanning..."
            } else {
                "Refresh"
            },
            UiButtonKind::Secondary,
            false,
        )),
        selectable: true,
        selected: st.selected_peer.map(str::to_owned),
        empty_text: "No nearby devices found".into(),
        empty_detail: "Open LocalSend on another device or connect by IP".into(),
        compact: false,
        items: peer_items,
        footer_left: Vec::new(),
        footer_right: Vec::new(),
    }];

    nodes.push(UiNode::Columns {
        left: left_col,
        right: right_col,
        split_pct: 50,
    });

    if st.settings.web_share {
        let lan_ip = local_lan_ipv4s()
            .first()
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "127.0.0.1".into());
        nodes.push(UiNode::CopyLink {
            label: "Web Share (open on any LAN browser)".into(),
            url: format!("https://{lan_ip}:{}/", st.settings.port),
        });
    }

    // Collapsible manual IP probe and optional receiver PIN (hidden by default).
    let manual_meta = match (!st.manual_addr.is_empty(), !st.target_pin.is_empty()) {
        (true, true) => format!("{} · PIN set", st.manual_addr),
        (true, false) => st.manual_addr.to_owned(),
        (false, true) => "PIN set".into(),
        (false, false) => {
            if st.show_manual {
                String::new()
            } else {
                "IP address or receiver PIN".into()
            }
        }
    };
    let manual_children = if st.show_manual {
        vec![UiNode::Columns {
            left: vec![UiNode::TextInput {
                id: "manual_addr".into(),
                label: "Connect by IP (optional)".into(),
                value: st.manual_addr.to_owned(),
                placeholder: "192.168.1.42:53317".into(),
                masked: false,
                submit_label: Some("Probe".into()),
            }],
            right: vec![UiNode::TextInput {
                id: "target_pin".into(),
                label: "Receiver PIN (if remote device requires one)".into(),
                value: st.target_pin.to_owned(),
                placeholder: "Leave blank if none".into(),
                masked: true,
                submit_label: Some("Set".into()),
            }],
            split_pct: 50,
        }]
    } else {
        Vec::new()
    };
    nodes.push(UiNode::Disclosure {
        id: "toggle_manual".into(),
        title: "Manual connect & PIN".into(),
        meta: manual_meta,
        expanded: st.show_manual,
        children: manual_children,
    });

    if !st.recent.is_empty() {
        let count = st.recent.len();
        let meta = if count == 1 {
            "1 item".into()
        } else {
            format!("{count} items")
        };
        let recent_children = if st.show_recent {
            let recent_items = st
                .recent
                .iter()
                .map(|r| {
                    let (action_id, action_label) = match &r.kind {
                        RecentKind::SavedFolder(_) => (
                            Some(format!("recent_open:{}", r.id)),
                            Some("Open Folder".into()),
                        ),
                        RecentKind::ReceivedText(_) => (
                            Some(format!("recent_copy:{}", r.id)),
                            Some("Copy Text".into()),
                        ),
                        RecentKind::SentInfo => (None, None),
                    };
                    UiListItem {
                        id: r.id.clone(),
                        title: r.title.clone(),
                        subtitle: r.subtitle.clone(),
                        badge: None,
                        favorite: false,
                        action_id,
                        action_label,
                        actions: Vec::new(),
                    }
                })
                .collect();
            vec![UiNode::List {
                id: "recent".into(),
                title: String::new(),
                header_action: None,
                selectable: false,
                selected: None,
                empty_text: String::new(),
                empty_detail: String::new(),
                compact: false,
                items: recent_items,
                footer_left: Vec::new(),
                footer_right: Vec::new(),
            }]
        } else {
            Vec::new()
        };
        nodes.push(UiNode::Disclosure {
            id: "toggle_recent".into(),
            title: "Recent Transfers".into(),
            meta,
            expanded: st.show_recent,
            children: recent_children,
        });
    }
}

fn build_settings(nodes: &mut Vec<UiNode>, st: &UiState<'_>) {
    let fav_items: Vec<UiListItem> = st
        .favorites
        .iter()
        .map(|f| UiListItem {
            id: f.fingerprint.clone(),
            title: f.alias.clone(),
            subtitle: format!("{}:{}", f.ip, f.port),
            badge: Some("Saved".into()),
            favorite: false,
            action_id: Some(format!("fav_remove:{}", f.fingerprint)),
            action_label: Some("Remove".into()),
            actions: Vec::new(),
        })
        .collect();

    let left_col = vec![
        UiNode::ToggleGroup {
            title: "Transfer behavior".into(),
            items: vec![
                UiToggleItem {
                    id: "receive_enabled".into(),
                    label: "Receive files on LAN".into(),
                    subtitle: "Accept incoming LocalSend v2.1 transfers".into(),
                    checked: st.settings.receive_enabled,
                },
                UiToggleItem {
                    id: "quick_save".into(),
                    label: "Quick Save".into(),
                    subtitle: "Auto-accept incoming transfers without prompting".into(),
                    checked: st.settings.quick_save,
                },
                UiToggleItem {
                    id: "verify_checksums".into(),
                    label: "Verify SHA-256 checksums".into(),
                    subtitle: "Reject corrupted uploads when a hash is provided".into(),
                    checked: st.settings.verify_checksums,
                },
                UiToggleItem {
                    id: "web_share".into(),
                    label: "Web Share download link".into(),
                    subtitle: "Serve queued files over HTTPS on your LAN".into(),
                    checked: st.settings.web_share,
                },
                UiToggleItem {
                    id: "clear_queue_after_send".into(),
                    label: "Clear queue after sending".into(),
                    subtitle: "Empty the send queue after transfers finish".into(),
                    checked: st.settings.clear_queue_after_send,
                },
            ],
        },
        UiNode::List {
            id: "favorites".into(),
            title: format!("Favorite Devices ({})", fav_items.len()),
            header_action: None,
            selectable: false,
            selected: None,
            empty_text: "Star a device in Transfer view to keep it pinned across scans.".into(),
            empty_detail: String::new(),
            compact: false,
            items: fav_items,
            footer_left: Vec::new(),
            footer_right: Vec::new(),
        },
    ];

    let right_col = vec![
        UiNode::SectionLabel {
            title: "Identity & Storage".into(),
        },
        UiNode::PathPicker {
            id: "save_dir".into(),
            label: "Save folder".into(),
            value: st.settings.save_dir.clone(),
            kind: PickerKind::Folder,
            button_label: Some("Change".into()),
        },
        UiNode::TextInput {
            id: "alias".into(),
            label: "Device alias".into(),
            value: st.settings.alias.clone(),
            placeholder: "HexaAgent".into(),
            masked: false,
            submit_label: Some("Save".into()),
        },
        UiNode::TextInput {
            id: "port".into(),
            label: "Server port (restarts listener)".into(),
            value: st.settings.port.to_string(),
            placeholder: "53317".into(),
            masked: false,
            submit_label: Some("Save".into()),
        },
        UiNode::TextInput {
            id: "pin".into(),
            label: "Incoming PIN (blank = off)".into(),
            value: st.settings.pin.clone(),
            placeholder: "No PIN".into(),
            masked: true,
            submit_label: Some("Save".into()),
        },
    ];

    nodes.push(UiNode::Columns {
        left: left_col,
        right: right_col,
        split_pct: 54,
    });

    nodes.push(UiNode::ToggleGroup {
        title: "Menu Bar / System Tray".into(),
        items: vec![UiToggleItem {
            id: "tray_enabled".into(),
            label: "Show LocalSend in tray menu".into(),
            subtitle: "Enable tray drop zone, quick peer send, and clipboard sending from the tray"
                .into(),
            checked: st.settings.tray_enabled,
        }],
    });

    nodes.push(UiNode::ToggleGroup {
        title: "Home Assistant".into(),
        items: vec![
            UiToggleItem {
                id: "ha_expose_plugin_switch".into(),
                label: "Plugin switch".into(),
                subtitle: "Expose switch.plugin_enabled to enable or disable LocalSend".into(),
                checked: st.settings.ha_expose_plugin_switch,
            },
            UiToggleItem {
                id: "ha_expose_receive".into(),
                label: "Receive switch".into(),
                subtitle: "Expose switch.receive to toggle incoming transfers".into(),
                checked: st.settings.ha_expose_receive,
            },
            UiToggleItem {
                id: "ha_expose_quick_save".into(),
                label: "Quick Save switch".into(),
                subtitle: "Expose switch.quick_save to toggle auto-accept".into(),
                checked: st.settings.ha_expose_quick_save,
            },
        ],
    });
}

pub fn single_line_preview(raw: &str, max_chars: usize) -> String {
    let mut out: String = raw
        .chars()
        .take(max_chars)
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect();
    if raw.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

pub fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Minimum bytes transferred before estimating speed/ETA (matches official LocalSend).
const MIN_BYTES_FOR_SPEED: u64 = 500 * 1024;
const MIN_ELAPSED_FOR_SPEED_MS: u128 = 500;

/// Format remaining duration compactly: `m:ss` under 1 hour, `Xh Ym` (or `Xh`) for >= 1 hour.
pub fn format_eta(seconds: u64) -> String {
    if seconds < 3600 {
        let m = seconds / 60;
        let s = seconds % 60;
        format!("{m}:{s:02}")
    } else {
        let h = seconds / 3600;
        let m = (seconds % 3600) / 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h {m}m")
        }
    }
}

/// Format transfer progress detail with speed and ETA once enough data has flowed.
pub fn format_transfer_detail(done: u64, total: u64, elapsed: std::time::Duration) -> String {
    let base = format!("{} / {}", human_bytes(done), human_bytes(total));
    if done < MIN_BYTES_FOR_SPEED || elapsed.as_millis() < MIN_ELAPSED_FOR_SPEED_MS {
        return base;
    }
    let secs = elapsed.as_secs_f64();
    if secs <= 0.0 {
        return base;
    }
    let bps = (done as f64 / secs) as u64;
    if bps == 0 {
        return base;
    }
    let remaining = total.saturating_sub(done);
    let eta_secs = remaining / bps;
    format!(
        "{base} · {}/s · {} left",
        human_bytes(bps),
        format_eta(eta_secs)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn eta_and_transfer_detail_format_cleanly() {
        assert_eq!(format_eta(0), "0:00");
        assert_eq!(format_eta(65), "1:05");
        assert_eq!(format_eta(3600), "1h");
        assert_eq!(format_eta(3660), "1h 1m");

        // Below 500 KB threshold: omit speed/ETA
        assert_eq!(
            format_transfer_detail(100_000, 10_000_000, Duration::from_secs(2)),
            "97.7 KB / 9.5 MB"
        );
        // 10 MB in 2s = 5 MB/s; 20 MB remaining = 4s
        let detail =
            format_transfer_detail(10 * 1024 * 1024, 30 * 1024 * 1024, Duration::from_secs(2));
        assert!(detail.contains("5.0 MB/s"), "got: {detail}");
        assert!(detail.contains("0:04 left"), "got: {detail}");
    }

    #[test]
    fn tray_items_respect_toggle_drop_and_favorites() {
        use crate::protocol::ProtocolType;
        use std::net::{IpAddr, Ipv4Addr};
        use std::time::Instant;

        let peers = vec![
            Peer {
                fingerprint: "fp-b".into(),
                alias: "Beta".into(),
                ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
                port: DEFAULT_PORT,
                protocol: ProtocolType::Https,
                device_model: None,
                device_type: None,
                last_seen: Instant::now(),
            },
            Peer {
                fingerprint: "fp-a".into(),
                alias: "Alpha".into(),
                ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 11)),
                port: DEFAULT_PORT,
                protocol: ProtocolType::Https,
                device_model: None,
                device_type: None,
                last_seen: Instant::now(),
            },
        ];
        let favs = vec![FavoritePeer {
            fingerprint: "fp-b".into(),
            alias: "Beta".into(),
            ip: "192.168.1.10".into(),
            port: DEFAULT_PORT,
        }];

        // Disabled -> empty
        let off = build_tray_items(&TrayBuildInput {
            tray_enabled: false,
            scanning: false,
            peers: &peers,
            favorites: &favs,
            pending_drop: None,
            progress: None,
            queue_len: 0,
            has_received_folder: false,
        });
        assert!(off.is_empty());

        // Idle -> single LocalSend submenu with favorites first for fast clipboard send
        let idle = build_tray_items(&TrayBuildInput {
            tray_enabled: true,
            scanning: false,
            peers: &peers,
            favorites: &favs,
            pending_drop: None,
            progress: None,
            queue_len: 0,
            has_received_folder: false,
        });
        assert_eq!(idle.len(), 1);
        assert_eq!(idle[0].label, "LocalSend");
        assert_eq!(
            idle[0].children[1].action_id.as_deref(),
            Some("tray_clip:fp-b")
        );
        assert_eq!(
            idle[0].children[2].action_id.as_deref(),
            Some("tray_clip:fp-a")
        );
        assert!(idle[0].children.iter().any(|i| {
            i.label == "Open Save Folder" && i.action_id.as_deref() == Some("tray_open_folder")
        }));

        // After receiving files -> tray item reflects received folder
        let received = build_tray_items(&TrayBuildInput {
            tray_enabled: true,
            scanning: false,
            peers: &peers,
            favorites: &favs,
            pending_drop: None,
            progress: None,
            queue_len: 0,
            has_received_folder: true,
        });
        assert!(received[0].children.iter().any(|i| {
            i.label == "Open Received Folder" && i.action_id.as_deref() == Some("tray_open_folder")
        }));

        // Pending drop -> direct top-level peer picker + cancel
        let drop_items = build_tray_items(&TrayBuildInput {
            tray_enabled: true,
            scanning: false,
            peers: &peers,
            favorites: &favs,
            pending_drop: Some(TrayPendingView {
                summary: "photo.jpg",
                total_bytes: 2048,
            }),
            progress: None,
            queue_len: 0,
            has_received_folder: false,
        });
        assert!(drop_items[0].label.contains("photo.jpg"));
        assert_eq!(
            drop_items[1].action_id.as_deref(),
            Some("tray_drop_send:fp-b")
        );
        assert_eq!(
            drop_items.last().and_then(|i| i.action_id.as_deref()),
            Some("tray_drop_cancel")
        );
    }
}
