//! Forel-inspired Operate-mode declarative UI builder for HexaFlow.
//! Main view: Watched Folders sidebar (left) + selectable folder rules & Dry Run (right).
//! Edit Rule view hides host & tab toolbars, keeping only the sticky Back/Save/Delete bar.
use crate::history::HistoryEntry;
use crate::protocol::{
    PickerKind, Tone, UiButton, UiDocument, UiIcon, UiListItem, UiNode, UiSegment, UiSelectOption,
    UiToggleItem,
};
use crate::rules::{
    Condition, ConditionKind, FlowConfig, MatchMode, PlatformOs, Rule, RuleAction, WatchedFolder,
};
use crate::watcher::DryRunItem;
use std::collections::BTreeSet;

pub const ALL_FOLDERS_KEY: &str = "__all__";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewTab {
    #[default]
    Rules,
    Activity,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaveTarget {
    RulesList,
    Tab(ViewTab),
}

#[derive(Clone, Debug)]
pub struct EditingRule {
    pub draft: Rule,
    pub original: Option<Rule>,
    pub pending_leave: Option<LeaveTarget>,
}

impl EditingRule {
    pub fn is_dirty(&self) -> bool {
        self.original.as_ref() != Some(&self.draft)
    }
}

#[derive(Clone, Debug)]
pub struct NoticeBanner {
    pub tone: Tone,
    pub title: String,
    pub detail: String,
}

#[derive(Default)]
pub struct UiState {
    pub tab: ViewTab,
    pub selected_folder: Option<String>,
    pub selected_rule: Option<String>,
    pub editing: Option<EditingRule>,
    pub dry_run_results: Vec<DryRunItem>,
    pub dry_run_total: usize,
    pub dry_run_ran: bool,
    pub dry_run_label: String,
    pub notice: Option<NoticeBanner>,
    pub denied_folders: BTreeSet<String>,
}

impl UiState {
    pub fn ensure_selection(&mut self, cfg: &FlowConfig) {
        if let Some(ed) = &self.editing
            && ed.original.is_some()
            && !cfg.rules.iter().any(|r| r.id == ed.draft.id)
        {
            self.editing = None;
        }
        let has_global_rules = cfg.rules.iter().any(|r| r.folder_id.is_none());
        let folder_valid = match self.selected_folder.as_deref() {
            Some(ALL_FOLDERS_KEY) => has_global_rules || cfg.watched_folders.is_empty(),
            Some(id) => cfg.watched_folders.iter().any(|f| f.id == id),
            None => false,
        };
        if !folder_valid {
            self.selected_folder = cfg
                .watched_folders
                .first()
                .map(|f| f.id.clone())
                .or_else(|| has_global_rules.then(|| ALL_FOLDERS_KEY.to_owned()));
        }
        if let Some(rid) = self.selected_rule.as_deref() {
            let folder_key = self.selected_folder.as_deref();
            let still_visible = cfg.rules.iter().any(|r| {
                r.id == rid
                    && match folder_key {
                        Some(ALL_FOLDERS_KEY) => r.folder_id.is_none(),
                        Some(fid) => r.folder_id.as_deref() == Some(fid),
                        None => true,
                    }
            });
            if !still_visible {
                self.selected_rule = None;
            }
        }
    }
}

pub fn build_ui(cfg: &FlowConfig, history: &[HistoryEntry], ui: &UiState) -> UiDocument {
    let mut sticky_top = Vec::new();
    let mut nodes = Vec::new();

    // Dedicated Edit Rule view hides both host `<- Plugins` bar and main plugin toolbar.
    if ui.tab == ViewTab::Rules
        && let Some(ed) = &ui.editing
    {
        if let Some(notice) = &ui.notice {
            sticky_top.push(UiNode::Banner {
                tone: notice.tone,
                title: notice.title.clone(),
                detail: notice.detail.clone(),
                actions: vec![UiButton::secondary("dismiss_notice", "Dismiss")],
            });
        }
        build_rule_editor_view(&mut sticky_top, &mut nodes, cfg, ed);
        return UiDocument {
            hide_host_header: true,
            sticky_top,
            nodes,
        };
    }

    let active_rules = cfg.enabled_rules_count();
    let active_folders = cfg.enabled_folders_count();
    let meta = if cfg.paused {
        format!("Paused · {} rule(s)", cfg.rules.len())
    } else if active_rules == 0 {
        format!("Idle · {active_folders} folder(s)")
    } else {
        format!("{active_rules} active · {active_folders} folder(s)")
    };

    let pause_btn = if cfg.paused {
        UiButton::primary("toggle_pause", "Resume Rules")
    } else {
        UiButton::secondary("toggle_pause", "Pause Rules")
    };

    sticky_top.push(UiNode::Toolbar {
        segments: vec![
            UiSegment {
                id: "tab:rules".into(),
                label: "Rules".into(),
                active: ui.tab == ViewTab::Rules,
            },
            UiSegment {
                id: "tab:activity".into(),
                label: "Activity".into(),
                active: ui.tab == ViewTab::Activity,
            },
            UiSegment {
                id: "tab:settings".into(),
                label: "Settings".into(),
                active: ui.tab == ViewTab::Settings,
            },
        ],
        meta,
        actions: vec![pause_btn],
    });

    if let Some(notice) = &ui.notice {
        nodes.push(UiNode::Banner {
            tone: notice.tone,
            title: notice.title.clone(),
            detail: notice.detail.clone(),
            actions: vec![UiButton::secondary("dismiss_notice", "Dismiss")],
        });
    }

    push_permission_banner(&mut nodes, cfg, ui);

    match ui.tab {
        ViewTab::Rules => build_forel_main_view(&mut sticky_top, &mut nodes, cfg, ui),
        ViewTab::Activity => build_activity_tab(&mut nodes, cfg, history),
        ViewTab::Settings => build_settings_tab(&mut nodes, cfg),
    }

    UiDocument {
        hide_host_header: false,
        sticky_top,
        nodes,
    }
}

fn push_permission_banner(nodes: &mut Vec<UiNode>, cfg: &FlowConfig, ui: &UiState) {
    let denied: Vec<&WatchedFolder> = cfg
        .watched_folders
        .iter()
        .filter(|f| f.enabled && ui.denied_folders.contains(&f.id))
        .collect();
    if denied.is_empty() {
        return;
    }
    let names = denied
        .iter()
        .map(|f| f.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let title = if denied.len() == 1 {
        format!("Permission needed for {}", denied[0].label)
    } else {
        format!("Permission needed for {} folders", denied.len())
    };
    let detail = if cfg!(target_os = "macos") {
        format!(
            "Allow HexaAgent in System Settings > Privacy & Security > Files & Folders for {names}, then click Check Access."
        )
    } else {
        format!("HexaFlow cannot read {names}. Check folder permissions, then click Check Access.")
    };
    let actions = if cfg!(target_os = "macos") {
        vec![
            UiButton::primary("open_files_privacy", "Open Privacy Settings"),
            UiButton::secondary("check_folder_access", "Check Access"),
        ]
    } else {
        vec![UiButton::primary("check_folder_access", "Check Access")]
    };
    nodes.push(UiNode::Banner {
        tone: Tone::Warn,
        title,
        detail,
        actions,
    });
}

/// Forel-inspired main screen: Watched Folders sidebar (left) + selectable folder rules (right).
fn build_forel_main_view(
    sticky_top: &mut Vec<UiNode>,
    nodes: &mut Vec<UiNode>,
    cfg: &FlowConfig,
    ui: &UiState,
) {
    if cfg.watched_folders.is_empty() && cfg.rules.is_empty() {
        nodes.push(UiNode::Banner {
            tone: Tone::Neutral,
            title: "No watched folders yet".into(),
            detail: "Add a folder to organize files automatically, or import an existing JSON/TOML rules file.".into(),
            actions: vec![
                UiButton::primary("folder_pick_new", "+ Add Folder")
                    .with_picker(PickerKind::Folder),
                UiButton::secondary("folder_add_downloads", "+ Downloads"),
                UiButton::secondary("import_rules", "Import Rules…")
                    .with_picker(PickerKind::Files),
            ],
        });
        return;
    }

    let mut folder_items: Vec<UiListItem> = cfg
        .watched_folders
        .iter()
        .map(|f| {
            let count = cfg
                .rules
                .iter()
                .filter(|r| r.folder_id.as_deref() == Some(f.id.as_str()))
                .count();
            let r_word = if count == 1 { "rule" } else { "rules" };
            let sub = if f.recursive {
                format!("{count} {r_word} · recursive")
            } else {
                format!("{count} {r_word}")
            };
            let fid = &f.id;
            let is_denied = f.enabled && ui.denied_folders.contains(fid);
            let (badge, tone, badge_action) = if !f.enabled {
                ("Off", Tone::Neutral, format!("folder_toggle_watch:{fid}"))
            } else if is_denied {
                (
                    "No Access",
                    Tone::Error,
                    format!("folder_check_access:{fid}"),
                )
            } else if cfg.paused {
                ("Paused", Tone::Warn, format!("folder_toggle_watch:{fid}"))
            } else {
                ("On", Tone::Ok, format!("folder_toggle_watch:{fid}"))
            };
            let mut context_actions = Vec::new();
            if is_denied {
                context_actions.push(UiButton::secondary(
                    format!("folder_check_access:{fid}"),
                    "Check Access",
                ));
                if cfg!(target_os = "macos") {
                    context_actions.push(UiButton::secondary(
                        "open_files_privacy",
                        "Open Privacy Settings",
                    ));
                }
            }
            context_actions.push(UiButton::secondary(
                format!("folder_toggle_watch:{fid}"),
                if f.enabled {
                    "Watch: On (Pause)"
                } else {
                    "Watch: Off (Enable)"
                },
            ));
            context_actions.push(UiButton::secondary(
                format!("folder_toggle_recursive:{fid}"),
                if f.recursive {
                    "Include Subfolders: On"
                } else {
                    "Include Subfolders: Off"
                },
            ));
            context_actions.push(
                UiButton::danger(format!("folder_del:{fid}"), "Remove Folder")
                    .with_icon(UiIcon::Trash),
            );
            UiListItem {
                id: fid.clone(),
                title: f.label.clone(),
                subtitle: sub,
                badge: Some(badge.into()),
                badge_tone: Some(tone),
                badge_action_id: Some(badge_action),
                favorite: false,
                action_id: None,
                action_label: None,
                actions: Vec::new(),
                context_actions,
            }
        })
        .collect();

    let global_count = cfg.rules.iter().filter(|r| r.folder_id.is_none()).count();
    if global_count > 0 {
        let r_word = if global_count == 1 { "rule" } else { "rules" };
        folder_items.push(UiListItem {
            id: ALL_FOLDERS_KEY.into(),
            title: "All folders".into(),
            subtitle: format!("{global_count} global {r_word}"),
            badge: None,
            badge_tone: None,
            badge_action_id: None,
            favorite: false,
            action_id: None,
            action_label: None,
            actions: Vec::new(),
            context_actions: Vec::new(),
        });
    }

    let has_downloads = cfg
        .watched_folders
        .iter()
        .any(|f| f.id == "downloads" || f.path == "{downloads}");
    let has_desktop = cfg
        .watched_folders
        .iter()
        .any(|f| f.id == "desktop" || f.path == "{desktop}");
    let mut folder_footer = Vec::new();
    if !has_downloads {
        folder_footer.push(UiButton::secondary("folder_add_downloads", "+ Downloads"));
    }
    if !has_desktop {
        folder_footer.push(UiButton::secondary("folder_add_desktop", "+ Desktop"));
    }

    let left = vec![UiNode::List {
        id: "folder_select".into(),
        title: String::new(),
        header_action: None,
        selectable: true,
        selected: ui.selected_folder.clone(),
        empty_text: "No folders".into(),
        empty_detail: String::new(),
        compact: false,
        items: folder_items,
        footer_left: folder_footer,
        footer_right: Vec::new(),
    }];

    let selected_key = ui.selected_folder.as_deref();
    let selected_folder = selected_key
        .filter(|k| *k != ALL_FOLDERS_KEY)
        .and_then(|id| cfg.watched_folders.iter().find(|f| f.id == id));

    let visible_rules: Vec<&Rule> = cfg
        .rules
        .iter()
        .filter(|r| match selected_key {
            Some(ALL_FOLDERS_KEY) => r.folder_id.is_none(),
            Some(fid) => r.folder_id.as_deref() == Some(fid),
            None => true,
        })
        .collect();

    let has_selected_rule = ui.selected_rule.is_some();
    let can_run_all = cfg.enabled_rules_count() > 0 && cfg.enabled_folders_count() > 0;
    let can_run = if has_selected_rule { true } else { can_run_all };

    let run_label = if has_selected_rule {
        "Run Now"
    } else {
        "Run All Rules"
    };

    // Sticky secondary bar aligned with the 32/68 columns below:
    // Left: Watched Folders + [+ Add] | Right: [+ New Rule] [Run Now/All] [Dry Run] ... [Edit Rule]
    sticky_top.push(UiNode::Columns {
        left: vec![UiNode::Toolbar {
            segments: Vec::new(),
            meta: "Watched Folders".into(),
            actions: vec![
                UiButton::secondary("folder_pick_new", "+ Add").with_picker(PickerKind::Folder),
            ],
        }],
        right: vec![UiNode::Columns {
            left: vec![UiNode::ButtonRow {
                buttons: vec![
                    UiButton::primary("rule_new", "+ New Rule"),
                    UiButton::secondary("run_now", run_label).disabled(!can_run),
                    UiButton::secondary("dry_run", "Dry Run").disabled(!can_run),
                ],
            }],
            right: vec![UiNode::Toolbar {
                segments: Vec::new(),
                meta: String::new(),
                actions: vec![
                    UiButton::secondary("rule_edit_selected", "Edit Rule")
                        .disabled(!has_selected_rule),
                ],
            }],
            split_pct: 74,
        }],
        split_pct: 32,
    });

    let mut right = Vec::new();

    let list_title = match selected_folder {
        Some(f) => format!("{} — {} rule(s)", f.label, visible_rules.len()),
        None => format!("All Folders — {} rule(s)", visible_rules.len()),
    };

    let visible_len = visible_rules.len();
    let rule_items: Vec<UiListItem> = visible_rules
        .iter()
        .enumerate()
        .map(|(v_idx, r)| {
            let (badge, tone) = if r.enabled {
                if cfg.paused {
                    ("Paused", Tone::Warn)
                } else {
                    ("Active", Tone::Ok)
                }
            } else if r.has_unsafe_action() {
                ("Review", Tone::Warn)
            } else {
                ("Off", Tone::Neutral)
            };
            let rid = &r.id;
            UiListItem {
                id: rid.clone(),
                title: if r.name.trim().is_empty() {
                    "Untitled Rule".into()
                } else {
                    r.name.clone()
                },
                subtitle: r.summary(),
                badge: Some(badge.into()),
                badge_tone: Some(tone),
                badge_action_id: Some(format!("rule_toggle:{rid}")),
                favorite: false,
                action_id: None,
                action_label: None,
                actions: vec![
                    UiButton::icon(format!("rule_up:{rid}"), UiIcon::ArrowUp).disabled(v_idx == 0),
                    UiButton::icon(format!("rule_down:{rid}"), UiIcon::ArrowDown)
                        .disabled(v_idx + 1 >= visible_len),
                ],
                context_actions: vec![
                    UiButton::secondary(format!("rule_dup:{rid}"), "Duplicate")
                        .with_icon(UiIcon::Copy),
                    UiButton::danger(format!("rule_del:{rid}"), "Delete").with_icon(UiIcon::Trash),
                ],
            }
        })
        .collect();

    right.push(UiNode::List {
        id: "rule_select".into(),
        title: list_title,
        header_action: None,
        selectable: true,
        selected: ui.selected_rule.clone(),
        empty_text: "No rules for this folder".into(),
        empty_detail: "Click + New Rule above or import a JSON/TOML rules file in Settings.".into(),
        compact: false,
        items: rule_items,
        footer_left: Vec::new(),
        footer_right: Vec::new(),
    });

    if ui.dry_run_ran {
        let dry_items: Vec<UiListItem> = ui
            .dry_run_results
            .iter()
            .enumerate()
            .map(|(i, item)| UiListItem {
                id: format!("dry_{i}"),
                title: format!("{} -> {}", item.file, item.rule_name),
                subtitle: item.preview.clone(),
                badge: Some("Match".into()),
                badge_tone: Some(Tone::Accent),
                badge_action_id: None,
                favorite: false,
                action_id: None,
                action_label: None,
                actions: Vec::new(),
                context_actions: Vec::new(),
            })
            .collect();
        let count_note = if ui.dry_run_total > dry_items.len() {
            format!(
                "showing {} of {} matches",
                dry_items.len(),
                ui.dry_run_total
            )
        } else {
            format!("{} match(es)", dry_items.len())
        };
        let title = if ui.dry_run_label.is_empty() {
            format!("Dry Run ({count_note})")
        } else {
            format!("Dry Run: {} ({count_note})", ui.dry_run_label)
        };
        right.push(UiNode::List {
            id: "dry_results".into(),
            title,
            header_action: Some(UiButton::secondary("clear_dry_run", "Clear")),
            selectable: false,
            selected: None,
            empty_text: "No matching files".into(),
            empty_detail: "Dry run checked files without modifying anything on disk.".into(),
            compact: false,
            items: dry_items,
            footer_left: Vec::new(),
            footer_right: Vec::new(),
        });
    }

    nodes.push(UiNode::Columns {
        left,
        right,
        split_pct: 32,
    });
}

/// Focused full-width draft rule editor with sticky Back/Save/Delete bar only.
fn build_rule_editor_view(
    sticky_top: &mut Vec<UiNode>,
    out: &mut Vec<UiNode>,
    cfg: &FlowConfig,
    ed: &EditingRule,
) {
    let rule = &ed.draft;
    let rid = &rule.id;
    let folder_name = cfg.folder_label(rule.folder_id.as_deref());
    let dirty = ed.is_dirty();

    sticky_top.push(UiNode::Columns {
        left: vec![UiNode::ButtonRow {
            buttons: vec![UiButton::secondary("rule_back", "<- Back to Rules")],
        }],
        right: vec![UiNode::Toolbar {
            segments: Vec::new(),
            meta: format!("Folder: {folder_name}"),
            actions: vec![
                UiButton::primary("rule_save", "Save Changes").disabled(!dirty),
                UiButton::danger("rule_delete", "Delete"),
            ],
        }],
        split_pct: 34,
    });

    if ed.pending_leave.is_some() {
        sticky_top.push(UiNode::Banner {
            tone: Tone::Warn,
            title: "Unsaved changes".into(),
            detail: "Save your edits to this rule or discard them before leaving.".into(),
            actions: vec![
                UiButton::primary("rule_save_and_leave", "Save & Leave"),
                UiButton::danger("rule_discard_and_leave", "Discard"),
                UiButton::secondary("rule_keep_editing", "Keep Editing"),
            ],
        });
    }

    out.push(UiNode::Columns {
        left: vec![UiNode::TextInput {
            id: format!("rule_name:{rid}"),
            label: "Rule name".into(),
            value: rule.name.clone(),
            placeholder: "e.g. Videos & Media".into(),
            masked: false,
            submit_label: Some("Apply".into()),
        }],
        right: vec![UiNode::ToggleGroup {
            title: String::new(),
            items: vec![
                UiToggleItem {
                    id: format!("rule_enabled:{rid}"),
                    label: "Enabled".into(),
                    subtitle: String::new(),
                    checked: rule.enabled,
                },
                UiToggleItem {
                    id: format!("rule_stop_on_match:{rid}"),
                    label: "Stop after match".into(),
                    subtitle: String::new(),
                    checked: rule.stop_on_match,
                },
                UiToggleItem {
                    id: format!("rule_notify:{rid}"),
                    label: "Notify when rule runs".into(),
                    subtitle: String::new(),
                    checked: rule.notify_on_run,
                },
            ],
        }],
        split_pct: 54,
    });

    // Conditions
    out.push(UiNode::SectionLabel {
        title: "Conditions".into(),
    });

    out.push(UiNode::Select {
        id: "rule_match_mode".into(),
        label: "Match".into(),
        options: vec![
            UiSelectOption::new("all", "All conditions (AND)"),
            UiSelectOption::new("any", "Any condition (OR)"),
        ],
        selected: match rule.match_mode {
            MatchMode::All => "all".into(),
            MatchMode::Any => "any".into(),
        },
    });

    for (cidx, cond) in rule.conditions.iter().enumerate() {
        build_condition_row(out, rid, cidx, cond);
    }

    out.push(UiNode::ButtonRow {
        buttons: vec![UiButton::secondary("cond_add", "+ Add Condition")],
    });

    // Actions
    out.push(UiNode::SectionLabel {
        title: "Actions".into(),
    });

    for (aidx, action) in rule.actions.iter().enumerate() {
        build_action_row(out, rid, aidx, action);
    }

    out.push(UiNode::ButtonRow {
        buttons: vec![UiButton::secondary("act_add", "+ Add Action")],
    });
}

fn build_condition_row(out: &mut Vec<UiNode>, rid: &str, idx: usize, cond: &Condition) {
    let type_select = UiNode::Select {
        id: format!("cond_type:{idx}"),
        label: format!("Condition {}", idx + 1),
        options: vec![
            UiSelectOption::new("extension_in", "Extension is in"),
            UiSelectOption::new("name_matches", "Filename matches"),
            UiSelectOption::new("media_parse", "Media parser"),
            UiSelectOption::new("is_screenshot", "Is screenshot"),
            UiSelectOption::new("pdf_pages", "PDF page count"),
            UiSelectOption::new("file_size", "File size (MB)"),
            UiSelectOption::new("file_age", "File age (hours)"),
            UiSelectOption::new("platform_is", "Operating system"),
        ],
        selected: cond.kind.type_id().into(),
    };

    match &cond.kind {
        ConditionKind::ExtensionIn { extensions } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::TextInput {
                    id: format!("cond_ext:{rid}:{idx}"),
                    label: "Extensions".into(),
                    value: extensions.join(", "),
                    placeholder: "pdf, docx, mp4, mkv".into(),
                    masked: false,
                    submit_label: Some("Apply".into()),
                }],
                split_pct: 36,
            });
        }
        ConditionKind::NameMatches {
            op,
            value,
            case_sensitive,
        } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::Select {
                    id: format!("cond_name_op:{idx}"),
                    label: "Operator".into(),
                    options: vec![
                        UiSelectOption::new("contains", "Contains"),
                        UiSelectOption::new("starts_with", "Starts with"),
                        UiSelectOption::new("ends_with", "Ends with"),
                        UiSelectOption::new("equals", "Equals"),
                        UiSelectOption::new("glob", "Glob (*, ?)"),
                        UiSelectOption::new("regex", "Regex"),
                    ],
                    selected: op.id().into(),
                }],
                split_pct: 50,
            });
            out.push(UiNode::Columns {
                left: vec![UiNode::TextInput {
                    id: format!("cond_name_val:{rid}:{idx}"),
                    label: "Pattern".into(),
                    value: value.clone(),
                    placeholder: "invoice or (?i)receipt_(\\d+) -> {1}".into(),
                    masked: false,
                    submit_label: Some("Apply".into()),
                }],
                right: vec![UiNode::ToggleGroup {
                    title: String::new(),
                    items: vec![UiToggleItem {
                        id: format!("cond_case:{idx}"),
                        label: "Case-sensitive".into(),
                        subtitle: String::new(),
                        checked: *case_sensitive,
                    }],
                }],
                split_pct: 66,
            });
        }
        ConditionKind::MediaParse {
            kind,
            strip_brackets,
            junk_words,
        } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::Select {
                    id: format!("cond_media_kind:{idx}"),
                    label: "Media kind".into(),
                    options: vec![
                        UiSelectOption::new("any_video", "All Videos (TV, Anime, Movie, Unsorted)"),
                        UiSelectOption::new("tv_show", "TV Show only (S01E02)"),
                        UiSelectOption::new("anime", "Anime only (EP 12 / - 12)"),
                        UiSelectOption::new("movie", "Movie only (Title + Year)"),
                    ],
                    selected: kind.id().into(),
                }],
                split_pct: 42,
            });
            out.push(UiNode::Columns {
                left: vec![UiNode::TextInput {
                    id: format!("cond_media_junk:{rid}:{idx}"),
                    label: "Junk words to strip".into(),
                    value: junk_words.clone(),
                    placeholder: "1080p, web-dl, x265, rarbg...".into(),
                    masked: false,
                    submit_label: Some("Apply".into()),
                }],
                right: vec![UiNode::ToggleGroup {
                    title: String::new(),
                    items: vec![UiToggleItem {
                        id: format!("cond_media_brackets:{idx}"),
                        label: "Strip [brackets]".into(),
                        subtitle: String::new(),
                        checked: *strip_brackets,
                    }],
                }],
                split_pct: 66,
            });
        }
        ConditionKind::IsScreenshot {
            use_os_metadata,
            pattern,
        } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::TextInput {
                    id: format!("cond_shot_pat:{rid}:{idx}"),
                    label: "Filename regex".into(),
                    value: pattern.clone(),
                    placeholder: r"(?i)^(screenshot|screen\s*shot)\b".into(),
                    masked: false,
                    submit_label: Some("Apply".into()),
                }],
                split_pct: 36,
            });
            out.push(UiNode::ToggleGroup {
                title: String::new(),
                items: vec![UiToggleItem {
                    id: format!("cond_shot_meta:{idx}"),
                    label: "Also check macOS screenshot metadata".into(),
                    subtitle: String::new(),
                    checked: *use_os_metadata,
                }],
            });
        }
        ConditionKind::PdfPages { op, pages } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::Select {
                    id: format!("cond_pdf_op:{idx}"),
                    label: "Comparison".into(),
                    options: vec![
                        UiSelectOption::new("gte", "At least (>=)"),
                        UiSelectOption::new("lte", "At most (<=)"),
                        UiSelectOption::new("gt", "More than (>)"),
                        UiSelectOption::new("lt", "Fewer than (<)"),
                    ],
                    selected: op.id().into(),
                }],
                split_pct: 50,
            });
            out.push(UiNode::TextInput {
                id: format!("cond_pdf_pages:{rid}:{idx}"),
                label: "Pages".into(),
                value: pages.to_string(),
                placeholder: "80".into(),
                masked: false,
                submit_label: Some("Apply".into()),
            });
        }
        ConditionKind::FileSize { op, mb } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::Select {
                    id: format!("cond_size_op:{idx}"),
                    label: "Comparison".into(),
                    options: vec![
                        UiSelectOption::new("gte", "At least (>=)"),
                        UiSelectOption::new("lte", "At most (<=)"),
                    ],
                    selected: op.id().into(),
                }],
                split_pct: 50,
            });
            out.push(UiNode::TextInput {
                id: format!("cond_size_mb:{rid}:{idx}"),
                label: "Size (MB)".into(),
                value: mb.to_string(),
                placeholder: "100".into(),
                masked: false,
                submit_label: Some("Apply".into()),
            });
        }
        ConditionKind::FileAge { op, hours } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::Select {
                    id: format!("cond_age_op:{idx}"),
                    label: "Comparison".into(),
                    options: vec![
                        UiSelectOption::new("gte", "Older than (>=)"),
                        UiSelectOption::new("lte", "Newer than (<=)"),
                    ],
                    selected: op.id().into(),
                }],
                split_pct: 50,
            });
            out.push(UiNode::TextInput {
                id: format!("cond_age_hours:{rid}:{idx}"),
                label: "Age (hours)".into(),
                value: hours.to_string(),
                placeholder: "24".into(),
                masked: false,
                submit_label: Some("Apply".into()),
            });
        }
        ConditionKind::PlatformIs { os } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::Select {
                    id: format!("cond_os:{idx}"),
                    label: "OS".into(),
                    options: vec![
                        UiSelectOption::new(PlatformOs::MacOS.id(), "macOS"),
                        UiSelectOption::new(PlatformOs::Windows.id(), "Windows"),
                        UiSelectOption::new(PlatformOs::Linux.id(), "Linux"),
                    ],
                    selected: os.id().into(),
                }],
                split_pct: 50,
            });
        }
    }

    out.push(UiNode::ButtonRow {
        buttons: vec![
            UiButton::secondary(
                format!("cond_negate:{idx}"),
                if cond.negate {
                    "NOT: On"
                } else {
                    "Invert (NOT)"
                },
            ),
            UiButton::danger(format!("cond_remove:{idx}"), "Remove"),
        ],
    });
}

fn build_action_row(out: &mut Vec<UiNode>, rid: &str, idx: usize, action: &RuleAction) {
    let type_select = UiNode::Select {
        id: format!("act_type:{idx}"),
        label: format!("Action {}", idx + 1),
        options: vec![
            UiSelectOption::new("move", "Move file"),
            UiSelectOption::new("copy", "Copy file"),
            UiSelectOption::new("rename", "Rename file"),
            UiSelectOption::new("move_to_trash", "Move to Trash"),
            UiSelectOption::new("delete", "Delete permanently"),
            UiSelectOption::new("extract_archive", "Extract archive"),
            UiSelectOption::new("install_mac_dmg", "Install macOS DMG"),
            UiSelectOption::new("run_script", "Run script / command"),
            UiSelectOption::new("notify", "Send notification"),
        ],
        selected: action.type_id().into(),
    };

    match action {
        RuleAction::Move {
            destination,
            collision,
        }
        | RuleAction::Copy {
            destination,
            collision,
        } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::Select {
                    id: format!("act_collision:{idx}"),
                    label: "If target exists".into(),
                    options: collision_options(),
                    selected: collision.id().into(),
                }],
                split_pct: 55,
            });
            out.push(UiNode::TextInput {
                id: format!("act_dest:{rid}:{idx}"),
                label: "Destination".into(),
                value: destination.clone(),
                placeholder:
                    "{downloads}/{kind_folder}/{name}  ·  {ym} {media_path} {stem} {ext_dot}"
                        .into(),
                masked: false,
                submit_label: Some("Apply".into()),
            });
            out.push(UiNode::ButtonRow {
                buttons: vec![
                    UiButton::secondary(format!("act_dest_pick:{idx}"), "Browse Folder")
                        .with_picker(PickerKind::Folder),
                    UiButton::danger(format!("act_remove:{idx}"), "Remove"),
                ],
            });
            return;
        }
        RuleAction::Rename { pattern, collision } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::Select {
                    id: format!("act_collision:{idx}"),
                    label: "If target exists".into(),
                    options: collision_options(),
                    selected: collision.id().into(),
                }],
                split_pct: 55,
            });
            out.push(UiNode::TextInput {
                id: format!("act_pattern:{rid}:{idx}"),
                label: "New filename".into(),
                value: pattern.clone(),
                placeholder: "{date}_{stem}{ext_dot}  ·  {yyyy} {mm} {dd} {clean_stem} {1}".into(),
                masked: false,
                submit_label: Some("Apply".into()),
            });
        }
        RuleAction::MoveToTrash => {
            out.push(type_select);
        }
        RuleAction::Delete => {
            out.push(type_select);
            out.push(UiNode::Banner {
                tone: Tone::Warn,
                title: "Permanent deletion".into(),
                detail: "Bypasses Trash. Prefer Move to Trash when reversible.".into(),
                actions: Vec::new(),
            });
        }
        RuleAction::ExtractArchive {
            destination,
            delete_archive,
        } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::ToggleGroup {
                    title: String::new(),
                    items: vec![UiToggleItem {
                        id: format!("act_del_after:{idx}"),
                        label: "Delete archive after extract".into(),
                        subtitle: String::new(),
                        checked: *delete_archive,
                    }],
                }],
                split_pct: 50,
            });
            out.push(UiNode::TextInput {
                id: format!("act_dest:{rid}:{idx}"),
                label: "Extract folder".into(),
                value: destination.clone(),
                placeholder: "{downloads}/Extracted/{stem}  ·  {dir} {ym}".into(),
                masked: false,
                submit_label: Some("Apply".into()),
            });
        }
        RuleAction::InstallMacDmg { delete_dmg } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::ToggleGroup {
                    title: String::new(),
                    items: vec![UiToggleItem {
                        id: format!("act_del_after:{idx}"),
                        label: "Delete .dmg after install".into(),
                        subtitle: String::new(),
                        checked: *delete_dmg,
                    }],
                }],
                split_pct: 50,
            });
        }
        RuleAction::RunScript {
            program,
            args,
            working_dir,
            timeout_secs,
        } => {
            out.push(UiNode::Columns {
                left: vec![type_select],
                right: vec![UiNode::TextInput {
                    id: format!("act_script_timeout:{rid}:{idx}"),
                    label: "Timeout (1–300s)".into(),
                    value: timeout_secs.to_string(),
                    placeholder: "30".into(),
                    masked: false,
                    submit_label: Some("Apply".into()),
                }],
                split_pct: 55,
            });
            out.push(UiNode::TextInput {
                id: format!("act_script_prog:{rid}:{idx}"),
                label: "Executable (direct exec, no shell)".into(),
                value: program.clone(),
                placeholder: "/usr/bin/python3".into(),
                masked: false,
                submit_label: Some("Apply".into()),
            });
            out.push(UiNode::Columns {
                left: vec![UiNode::TextInput {
                    id: format!("act_script_args:{rid}:{idx}"),
                    label: "Arguments (quote spaces)".into(),
                    value: format_args_line(args),
                    placeholder: "script.py \"{path}\" \"{name}\" \"{dest}\"".into(),
                    masked: false,
                    submit_label: Some("Apply".into()),
                }],
                right: vec![UiNode::TextInput {
                    id: format!("act_script_cwd:{rid}:{idx}"),
                    label: "Working dir (optional)".into(),
                    value: working_dir.clone().unwrap_or_default(),
                    placeholder: "{dir} or {downloads}".into(),
                    masked: false,
                    submit_label: Some("Apply".into()),
                }],
                split_pct: 62,
            });
        }
        RuleAction::Notify { title, message } => {
            out.push(type_select);
            out.push(UiNode::Columns {
                left: vec![UiNode::TextInput {
                    id: format!("act_notify_title:{rid}:{idx}"),
                    label: "Title".into(),
                    value: title.clone(),
                    placeholder: "HexaFlow".into(),
                    masked: false,
                    submit_label: Some("Apply".into()),
                }],
                right: vec![UiNode::TextInput {
                    id: format!("act_notify_msg:{rid}:{idx}"),
                    label: "Message".into(),
                    value: message.clone(),
                    placeholder: "Moved {name} -> {dest}".into(),
                    masked: false,
                    submit_label: Some("Apply".into()),
                }],
                split_pct: 42,
            });
        }
    }

    out.push(UiNode::ButtonRow {
        buttons: vec![UiButton::danger(format!("act_remove:{idx}"), "Remove")],
    });
}

fn collision_options() -> Vec<UiSelectOption> {
    vec![
        UiSelectOption::new("skip", "Skip"),
        UiSelectOption::new("auto_rename", "Auto-rename (1)"),
        UiSelectOption::new("overwrite", "Overwrite"),
    ]
}

fn build_activity_tab(nodes: &mut Vec<UiNode>, cfg: &FlowConfig, history: &[HistoryEntry]) {
    let log_items: Vec<UiListItem> = history
        .iter()
        .map(|entry| {
            let badge = if entry.undone {
                "Undone"
            } else {
                match entry.tone {
                    Tone::Ok => "Done",
                    Tone::Error => "Error",
                    Tone::Warn => "Warn",
                    Tone::Accent => "Info",
                    Tone::Neutral => "Skip",
                }
            };
            let can_undo = !entry.undone && entry.undo.is_some();
            UiListItem {
                id: entry.id.clone(),
                title: format!("[{}] {}", entry.timestamp, entry.rule_name),
                subtitle: entry.summary.clone(),
                badge: Some(badge.into()),
                badge_tone: Some(entry.tone),
                badge_action_id: None,
                favorite: false,
                action_id: can_undo.then(|| format!("undo:{}", entry.id)),
                action_label: can_undo.then(|| "Undo".into()),
                actions: Vec::new(),
                context_actions: Vec::new(),
            }
        })
        .collect();

    nodes.push(UiNode::List {
        id: "activity_log".into(),
        title: format!("History ({} / {})", log_items.len(), cfg.history_limit),
        header_action: (!log_items.is_empty()).then(|| UiButton::secondary("clear_log", "Clear")),
        selectable: false,
        selected: None,
        empty_text: "No activity yet".into(),
        empty_detail: "Processed files appear here with 1-click Undo.".into(),
        compact: false,
        items: log_items,
        footer_left: Vec::new(),
        footer_right: Vec::new(),
    });
}

fn build_settings_tab(nodes: &mut Vec<UiNode>, cfg: &FlowConfig) {
    nodes.push(UiNode::SectionLabel {
        title: "Import & Export".into(),
    });

    nodes.push(UiNode::ButtonRow {
        buttons: vec![
            UiButton::primary("import_rules", "Import Rules (JSON / TOML)…")
                .with_picker(PickerKind::Files),
            UiButton::secondary("export_rules", "Export Rules (JSON)"),
        ],
    });

    nodes.push(UiNode::SectionLabel {
        title: "Home Assistant".into(),
    });

    nodes.push(UiNode::ToggleGroup {
        title: String::new(),
        items: vec![
            UiToggleItem {
                id: "ha_expose_plugin_switch".into(),
                label: "Plugin switch".into(),
                subtitle: "Expose switch.plugin_enabled to enable or disable HexaFlow".into(),
                checked: cfg.ha_expose_plugin_switch,
            },
            UiToggleItem {
                id: "ha_expose_switch".into(),
                label: "Rules switch".into(),
                subtitle: "Expose switch.rules_active to pause or resume rules".into(),
                checked: cfg.ha_expose_switch,
            },
            UiToggleItem {
                id: "ha_expose_status".into(),
                label: "Status sensor".into(),
                subtitle: "Expose sensor.status (Running / Paused / Idle)".into(),
                checked: cfg.ha_expose_status,
            },
            UiToggleItem {
                id: "ha_expose_last_match".into(),
                label: "Last match sensor".into(),
                subtitle: "Expose sensor.last_match with the latest rule action".into(),
                checked: cfg.ha_expose_last_match,
            },
        ],
    });

    nodes.push(UiNode::SectionLabel {
        title: "Watcher & History".into(),
    });

    nodes.push(UiNode::Columns {
        left: vec![UiNode::TextInput {
            id: "cfg_debounce_ms".into(),
            label: "Debounce delay (ms)".into(),
            value: cfg.debounce_ms.to_string(),
            placeholder: "2000".into(),
            masked: false,
            submit_label: Some("Save".into()),
        }],
        right: vec![UiNode::TextInput {
            id: "cfg_stability_checks".into(),
            label: "Stability polls (500ms each)".into(),
            value: cfg.stability_checks.to_string(),
            placeholder: "2".into(),
            masked: false,
            submit_label: Some("Save".into()),
        }],
        split_pct: 50,
    });

    nodes.push(UiNode::Columns {
        left: vec![UiNode::TextInput {
            id: "cfg_history_limit".into(),
            label: "History cap (10–500 entries)".into(),
            value: cfg.history_limit.to_string(),
            placeholder: "50".into(),
            masked: false,
            submit_label: Some("Save".into()),
        }],
        right: vec![UiNode::TextInput {
            id: "cfg_ignore_exts".into(),
            label: "Ignored extensions".into(),
            value: cfg.ignore_extensions.join(", "),
            placeholder: "crdownload, part, download, tmp".into(),
            masked: false,
            submit_label: Some("Save".into()),
        }],
        split_pct: 42,
    });

    nodes.push(UiNode::ToggleGroup {
        title: String::new(),
        items: vec![
            UiToggleItem {
                id: "cfg_ignore_hidden".into(),
                label: "Ignore hidden files (dotfiles)".into(),
                subtitle: String::new(),
                checked: cfg.ignore_hidden,
            },
            UiToggleItem {
                id: "cfg_mcp_enabled".into(),
                label: "Enable MCP server (LLM rule authoring)".into(),
                subtitle: "Allow LLMs to connect via hexa-flow --mcp or hexa-flow cli".into(),
                checked: cfg.mcp_enabled,
            },
        ],
    });
}

pub fn format_args_line(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if arg.contains(char::is_whitespace) || arg.contains('"') {
                format!("\"{}\"", arg.replace('"', "\\\""))
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn parse_args_line(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut quote_char = '"';
    let mut escape = false;

    for ch in raw.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escape = true;
            continue;
        }
        if in_quotes {
            if ch == quote_char {
                in_quotes = false;
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            in_quotes = true;
            quote_char = ch;
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_line_roundtrips_quoted_paths() {
        let parsed = parse_args_line(r#"/opt/run.py --input "{path}" "my arg""#);
        assert_eq!(parsed, vec!["/opt/run.py", "--input", "{path}", "my arg"]);
        let formatted = format_args_line(&parsed);
        assert_eq!(parse_args_line(&formatted), parsed);
    }
}
