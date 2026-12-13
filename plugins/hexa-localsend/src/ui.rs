//! Declarative `UiDocument` builder for `hexa-localsend` (`Transfer` | `Settings` sub-views).
use crate::{
    client::QueuedFile,
    discovery::{Peer, local_lan_ipv4s},
    protocol::{
        DEFAULT_PORT, FileDto, PickerKind, Tone, UiButton, UiButtonKind, UiChecklistItem,
        UiDocument, UiListItem, UiNode, UiSegment, UiToggleItem,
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
            UiListItem {
                id: p.fingerprint.clone(),
                title: p.alias.clone(),
                subtitle: format!("{addr} · {model}"),
                badge: Some(p.protocol.as_str().to_uppercase()),
                favorite: is_fav,
                action_id: Some(format!("fav_toggle:{}", p.fingerprint)),
                action_label: Some(if is_fav {
                    "Unstar".into()
                } else {
                    "Star".into()
                }),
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
