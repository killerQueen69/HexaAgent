//! Declarative `UiDocument` layout, hit-testing, input, and paint renderer for `Page::Plugin`.
use super::super::dialog_canvas::{
    BODY_PX, BadgeTone, ButtonKind, Canvas, ControlState, SMALL_PX, TOGGLE_W, TextEdit,
    button_width, column_at_px, fit_text_px, hit_test, measure_text,
};
use super::{BUTTON_HEIGHT, CONTENT_LEFT, RIGHT};
use crate::plugins::{
    PluginSnapshot, PluginState,
    protocol::{
        HostMessage, PickerKind, PluginId, Tone, UiButton, UiButtonKind, UiDocument, UiIcon,
        UiListItem, UiNode, UiSelectOption, UiToggleItem,
    },
};
use std::collections::{BTreeMap, BTreeSet};
use tao::{
    event::{KeyEvent, MouseScrollDelta},
    keyboard::{KeyCode, ModifiersState},
};

const NODE_GAP: u32 = 12;
const COL_GAP: u32 = 14;
const SECTION_HEAD_H: u32 = 26;
const DISCLOSURE_HEADER_H: u32 = 38;
const LIST_ITEM_H: u32 = 54;
const COMPACT_LIST_ITEM_H: u32 = 38;
const LIST_FOOTER_H: u32 = 46;
const CHECK_ITEM_H: u32 = 36;
const INPUT_H: u32 = 34;
const SMALL_BTN_H: u32 = 28;
const TOOLBAR_H: u32 = 34;
const MAX_INPUT_BYTES: usize = 512;

pub fn tone_to_badge(tone: Tone) -> BadgeTone {
    match tone {
        Tone::Neutral => BadgeTone::Muted,
        Tone::Ok => BadgeTone::Success,
        Tone::Warn => BadgeTone::Warning,
        Tone::Error => BadgeTone::Error,
        Tone::Accent => BadgeTone::Accent,
    }
}

#[derive(Clone, Debug)]
pub enum PluginUiAction {
    Send(PluginId, HostMessage),
    PickPath {
        plugin_id: PluginId,
        picker_id: String,
        kind: PickerKind,
        initial: String,
    },
    CopyText(String),
    OpenUrl(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Action(String),
    Toggle(String, bool),
    InputBox {
        id: String,
        masked: bool,
        text_x: u32,
        columns: usize,
    },
    InputSubmit(String),
    PathPick {
        id: String,
        kind: PickerKind,
        initial: String,
    },
    ListSelect(String, String),
    ChecklistToggle {
        list_id: String,
        item_id: String,
    },
    CopyLink(String),
    OpenLink(String),
    SelectToggle {
        id: String,
        anchor: [u32; 4],
    },
    SelectOption {
        id: String,
        value: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OpenSelect {
    pub(super) id: String,
    pub(super) anchor: [u32; 4],
    pub(super) scroll: usize,
    pub(super) max_scroll: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OpenContextMenu {
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) actions: Vec<UiButton>,
}

#[derive(Default)]
pub(super) struct PluginPageState {
    pub(super) active_plugin: Option<PluginId>,
    pub(super) scroll: u32,
    pub(super) max_scroll: u32,
    pub(super) hovered_files: bool,
    pub(super) focused_input: Option<String>,
    pub(super) open_select: Option<OpenSelect>,
    pub(super) open_context_menu: Option<OpenContextMenu>,
    pub(super) context_menu_bounds: Option<[u32; 4]>,
    pub(super) context_targets: Vec<([u32; 4], Vec<UiButton>)>,
    pub(super) drafts: BTreeMap<String, String>,
    pub(super) edits: BTreeMap<String, TextEdit>,
    pub(super) hit_targets: Vec<([u32; 4], Target)>,
    pub(super) hovered: Option<Target>,
    pub(super) pressed: Option<Target>,
    pub(super) node_heights: Vec<u32>,
    pub(super) had_scrollbar: bool,
}

fn find_doc_node<'a, T>(doc: &'a UiDocument, f: &impl Fn(&'a UiNode) -> Option<T>) -> Option<T> {
    find_node(&doc.sticky_top, f).or_else(|| find_node(&doc.nodes, f))
}

fn find_node<'a, T>(nodes: &'a [UiNode], f: &impl Fn(&'a UiNode) -> Option<T>) -> Option<T> {
    for node in nodes {
        if let Some(found) = f(node) {
            return Some(found);
        }
        match node {
            UiNode::Columns { left, right, .. } => {
                if let Some(found) = find_node(left, f).or_else(|| find_node(right, f)) {
                    return Some(found);
                }
            }
            UiNode::Disclosure {
                expanded: true,
                children,
                ..
            } => {
                if let Some(found) = find_node(children, f) {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

fn collect_live_control_ids<'a>(
    nodes: &'a [UiNode],
    inputs: &mut BTreeSet<&'a str>,
    selects: &mut BTreeSet<&'a str>,
) {
    for node in nodes {
        match node {
            UiNode::TextInput { id, .. } => {
                inputs.insert(id.as_str());
            }
            UiNode::Select { id, .. } => {
                selects.insert(id.as_str());
            }
            UiNode::Columns { left, right, .. } => {
                collect_live_control_ids(left, inputs, selects);
                collect_live_control_ids(right, inputs, selects);
            }
            UiNode::Disclosure {
                expanded: true,
                children,
                ..
            } => {
                collect_live_control_ids(children, inputs, selects);
            }
            _ => {}
        }
    }
}

impl PluginPageState {
    pub(super) fn prune_stale_doc_state(&mut self, doc: Option<&UiDocument>) {
        let Some(doc) = doc else {
            self.focused_input = None;
            self.open_select = None;
            self.open_context_menu = None;
            self.context_menu_bounds = None;
            self.drafts.clear();
            self.edits.clear();
            return;
        };
        let mut live_inputs = BTreeSet::new();
        let mut live_selects = BTreeSet::new();
        collect_live_control_ids(&doc.sticky_top, &mut live_inputs, &mut live_selects);
        collect_live_control_ids(&doc.nodes, &mut live_inputs, &mut live_selects);
        self.drafts
            .retain(|id, _| live_inputs.contains(id.as_str()));
        self.edits.retain(|id, _| live_inputs.contains(id.as_str()));
        if self
            .focused_input
            .as_deref()
            .is_some_and(|id| !live_inputs.contains(id))
        {
            self.focused_input = None;
        }
        if self
            .open_select
            .as_ref()
            .is_some_and(|s| !live_selects.contains(s.id.as_str()))
        {
            self.open_select = None;
        }
    }

    pub(super) fn sync_plugin(&mut self, id: Option<&PluginId>) {
        if self.active_plugin.as_ref() != id {
            self.active_plugin = id.cloned();
            self.scroll = 0;
            self.max_scroll = 0;
            self.hovered_files = false;
            self.focused_input = None;
            self.open_select = None;
            self.open_context_menu = None;
            self.context_menu_bounds = None;
            self.context_targets.clear();
            self.drafts.clear();
            self.edits.clear();
            self.hit_targets.clear();
            self.hovered = None;
            self.pressed = None;
            self.node_heights.clear();
            self.had_scrollbar = false;
        }
    }

    pub(super) fn on_wheel(&mut self, delta: MouseScrollDelta) -> bool {
        let dy = match delta {
            MouseScrollDelta::LineDelta(_, y) => y * 36.0,
            MouseScrollDelta::PixelDelta(pos) => pos.y as f32,
            _ => 0.0,
        };
        if dy == 0.0 {
            return false;
        }
        if let Some(sel) = self.open_select.as_mut() {
            if sel.max_scroll == 0 || dy.abs() < 4.0 {
                return false;
            }
            let step = (dy.abs() / 24.0).round().max(1.0) as usize;
            let next = if dy < 0.0 {
                sel.scroll.saturating_add(step).min(sel.max_scroll)
            } else {
                sel.scroll.saturating_sub(step)
            };
            if next != sel.scroll {
                sel.scroll = next;
                return true;
            }
            return false;
        }
        if self.max_scroll == 0 {
            return false;
        }
        // Ignore tiny trackpad jitter (e.g. macOS two-finger right-click lift) while a popup is open.
        if self.open_context_menu.is_some() && dy.abs() < 12.0 {
            return false;
        }
        let next = (self.scroll as f32 - dy).clamp(0.0, self.max_scroll as f32) as u32;
        if next != self.scroll {
            self.scroll = next;
            self.open_context_menu = None;
            self.context_menu_bounds = None;
            true
        } else {
            false
        }
    }

    pub(super) fn open_context_at(&mut self, x: f64, y: f64) -> bool {
        self.open_select = None;
        self.focused_input = None;
        self.pressed = None;
        if let Some((_, actions)) = self
            .context_targets
            .iter()
            .rev()
            .find(|(b, _)| hit_test(*b, x, y))
        {
            self.open_context_menu = Some(OpenContextMenu {
                x: x.max(0.0) as u32,
                y: y.max(0.0) as u32,
                actions: actions.clone(),
            });
            self.context_menu_bounds = None;
            true
        } else {
            self.context_menu_bounds = None;
            self.open_context_menu.take().is_some()
        }
    }

    pub(super) fn hit_at(&self, x: f64, y: f64) -> Option<Target> {
        self.hit_targets
            .iter()
            .rev()
            .find(|(b, _)| hit_test(*b, x, y))
            .map(|(_, t)| t.clone())
    }

    pub(super) fn flush_dirty_input(
        &mut self,
        snapshot: &PluginSnapshot,
    ) -> Option<PluginUiAction> {
        let id = self.focused_input.take()?;
        self.edits.remove(&id);
        let draft = self.drafts.remove(&id)?;
        let current = snapshot
            .ui
            .as_ref()
            .and_then(|doc| {
                find_doc_node(doc, &|n| match n {
                    UiNode::TextInput { id: nid, value, .. } if nid == &id => Some(value.clone()),
                    _ => None,
                })
            })
            .unwrap_or_default();
        (draft != current).then(|| {
            PluginUiAction::Send(snapshot.id.clone(), HostMessage::Input { id, value: draft })
        })
    }

    pub(super) fn activate(
        &mut self,
        target: Target,
        click_x: f64,
        snapshot: &PluginSnapshot,
    ) -> Option<PluginUiAction> {
        self.open_context_menu = None;
        self.context_menu_bounds = None;
        let pid = snapshot.id.clone();
        match target {
            Target::SelectToggle { id, anchor } => {
                self.focused_input = None;
                if self.open_select.as_ref().is_some_and(|s| s.id == id) {
                    self.open_select = None;
                } else {
                    self.open_select = Some(OpenSelect {
                        id,
                        anchor,
                        scroll: 0,
                        max_scroll: 0,
                    });
                }
                None
            }
            Target::SelectOption { id, value } => {
                self.focused_input = None;
                self.open_select = None;
                Some(PluginUiAction::Send(pid, HostMessage::Select { id, value }))
            }
            Target::InputBox {
                id,
                masked,
                text_x,
                columns,
            } => {
                self.open_select = None;
                let current = self.input_value(&id, snapshot);
                self.drafts
                    .entry(id.clone())
                    .or_insert_with(|| current.clone());
                let rel_x = (click_x as f32 - text_x as f32).max(0.0);
                let col = if masked {
                    let stars = "*".repeat(current.chars().count());
                    column_at_px(&stars, rel_x, BODY_PX)
                } else {
                    column_at_px(&current, rel_x, BODY_PX)
                };
                let edit = self
                    .edits
                    .entry(id.clone())
                    .or_insert_with(|| TextEdit::at_end(&current));
                edit.place(current.chars().count(), col, columns.max(1));
                self.focused_input = Some(id);
                None
            }
            Target::InputSubmit(id) => {
                self.open_select = None;
                let val = self
                    .drafts
                    .remove(&id)
                    .unwrap_or_else(|| self.input_value(&id, snapshot));
                self.edits.remove(&id);
                if self.focused_input.as_deref() == Some(&id) {
                    self.focused_input = None;
                }
                Some(PluginUiAction::Send(
                    pid,
                    HostMessage::Input { id, value: val },
                ))
            }
            Target::Action(id) => {
                self.focused_input = None;
                self.open_select = None;
                Some(PluginUiAction::Send(pid, HostMessage::Action { id }))
            }
            Target::Toggle(id, next) => {
                self.focused_input = None;
                self.open_select = None;
                Some(PluginUiAction::Send(
                    pid,
                    HostMessage::Toggle { id, value: next },
                ))
            }
            Target::PathPick { id, kind, initial } => {
                self.focused_input = None;
                self.open_select = None;
                Some(PluginUiAction::PickPath {
                    plugin_id: pid,
                    picker_id: id,
                    kind,
                    initial,
                })
            }
            Target::ListSelect(id, value) => {
                self.focused_input = None;
                self.open_select = None;
                self.drafts.clear();
                self.edits.clear();
                Some(PluginUiAction::Send(pid, HostMessage::Select { id, value }))
            }
            Target::ChecklistToggle { list_id, item_id } => {
                self.focused_input = None;
                self.open_select = None;
                let selected = snapshot
                    .ui
                    .as_ref()
                    .and_then(|doc| {
                        find_doc_node(doc, &|node| match node {
                            UiNode::Checklist { id, items, .. } if id == &list_id => Some(
                                items
                                    .iter()
                                    .filter_map(|item| {
                                        let next = if item.id == item_id {
                                            !item.checked
                                        } else {
                                            item.checked
                                        };
                                        next.then(|| item.id.clone())
                                    })
                                    .collect(),
                            ),
                            _ => None,
                        })
                    })
                    .unwrap_or_default();
                Some(PluginUiAction::Send(
                    pid,
                    HostMessage::Checklist {
                        id: list_id,
                        selected,
                    },
                ))
            }
            Target::CopyLink(url) => Some(PluginUiAction::CopyText(url)),
            Target::OpenLink(url) => Some(PluginUiAction::OpenUrl(url)),
        }
    }

    pub(super) fn dismiss_select_for_key(&mut self, key: KeyCode) -> bool {
        if key == KeyCode::Escape
            && (self.open_select.is_some() || self.open_context_menu.is_some())
        {
            self.open_select = None;
            self.open_context_menu = None;
            self.context_menu_bounds = None;
            true
        } else {
            false
        }
    }

    pub(super) fn handle_key(
        &mut self,
        event: &KeyEvent,
        modifiers: ModifiersState,
        snapshot: &PluginSnapshot,
    ) -> Option<Result<Option<PluginUiAction>, &'static str>> {
        if self.dismiss_select_for_key(event.physical_key) {
            return Some(Ok(None));
        }
        let id = self.focused_input.clone()?;
        match event.physical_key {
            KeyCode::Escape => {
                self.focused_input = None;
                return Some(Ok(None));
            }
            KeyCode::Enter | KeyCode::NumpadEnter => {
                let value = self
                    .drafts
                    .remove(&id)
                    .unwrap_or_else(|| self.input_value(&id, snapshot));
                self.edits.remove(&id);
                self.focused_input = None;
                return Some(Ok(Some(PluginUiAction::Send(
                    snapshot.id.clone(),
                    HostMessage::Input { id, value },
                ))));
            }
            _ => {}
        }
        let masked = snapshot
            .ui
            .as_ref()
            .and_then(|doc| {
                find_doc_node(doc, &|n| match n {
                    UiNode::TextInput {
                        id: nid, masked, ..
                    } if nid == &id => Some(*masked),
                    _ => None,
                })
            })
            .unwrap_or(false);
        let initial = self.input_value(&id, snapshot);
        let draft = self
            .drafts
            .entry(id.clone())
            .or_insert_with(|| initial.clone());
        let edit = self
            .edits
            .entry(id)
            .or_insert_with(|| TextEdit::at_end(draft));
        match edit.key(draft, event, modifiers, MAX_INPUT_BYTES, masked) {
            Ok(_) => Some(Ok(None)),
            Err(err) => Some(Err(err)),
        }
    }

    fn input_value(&self, id: &str, snapshot: &PluginSnapshot) -> String {
        if let Some(d) = self.drafts.get(id) {
            return d.clone();
        }
        snapshot
            .ui
            .as_ref()
            .and_then(|doc| {
                find_doc_node(doc, &|n| match n {
                    UiNode::TextInput { id: nid, value, .. } if nid == id => Some(value.clone()),
                    _ => None,
                })
            })
            .unwrap_or_default()
    }
}

pub(super) fn paint_plugin_viewport(
    p: &mut Canvas,
    state: &mut PluginPageState,
    snapshot: &PluginSnapshot,
    viewport_top: u32,
    viewport_bottom: u32,
) {
    state.hit_targets.clear();
    state.context_targets.clear();
    let pal = p.palette();
    let content_x = CONTENT_LEFT;
    let full_w = RIGHT - CONTENT_LEFT;
    let view_h = viewport_bottom.saturating_sub(viewport_top);

    let Some(doc) = &snapshot.ui else {
        let (msg, border, bg, text_color) = if snapshot.ha_blocked {
            (
                "Disabled because HA features are disabled. Enable HA features to use this plugin.",
                pal.danger_border,
                pal.danger_bg,
                pal.danger_ink,
            )
        } else {
            let msg = match &snapshot.state {
                PluginState::Stopped => "Plugin is turned off. Enable it from the Plugins list.",
                PluginState::Starting => "Starting plugin...",
                PluginState::Running => "Waiting for plugin UI...",
                PluginState::Crashed { .. } => {
                    if snapshot.detail.is_empty() {
                        "Plugin stopped unexpectedly. Click Restart to try again."
                    } else {
                        snapshot.detail.as_str()
                    }
                }
            };
            (msg, pal.border, pal.surface, pal.muted)
        };
        p.card([content_x, viewport_top, full_w, 72], 8, border, bg);
        let line = fit_text_px(msg, full_w.saturating_sub(32), BODY_PX, false);
        p.text_sized(
            content_x + 16,
            viewport_top + 26,
            &line,
            BODY_PX,
            false,
            text_color,
        );
        state.max_scroll = 0;
        state.scroll = 0;
        return;
    };

    let sticky_h = if doc.sticky_top.is_empty() {
        0
    } else {
        measure_nodes_height(&doc.sticky_top, full_w) + NODE_GAP
    };
    let scroll_top = (viewport_top + sticky_h).min(viewport_bottom);
    let scroll_view_h = viewport_bottom.saturating_sub(scroll_top);

    // Reuse previous overflow state as a hint so scrollable pages measure nodes once,
    // not twice (full_w -> full_w - 10) + a third time inside paint_nodes.
    let narrow_w = full_w.saturating_sub(10);
    let mut node_heights = std::mem::take(&mut state.node_heights);
    let (content_w, scroll_total_h) = if state.had_scrollbar {
        let narrow_h = fill_node_heights(&doc.nodes, narrow_w, &mut node_heights) + 4;
        if narrow_h > scroll_view_h {
            (narrow_w, narrow_h)
        } else {
            let full_h = fill_node_heights(&doc.nodes, full_w, &mut node_heights) + 4;
            if full_h > scroll_view_h {
                (
                    narrow_w,
                    fill_node_heights(&doc.nodes, narrow_w, &mut node_heights) + 4,
                )
            } else {
                (full_w, full_h)
            }
        }
    } else {
        let full_h = fill_node_heights(&doc.nodes, full_w, &mut node_heights) + 4;
        if full_h > scroll_view_h {
            (
                narrow_w,
                fill_node_heights(&doc.nodes, narrow_w, &mut node_heights) + 4,
            )
        } else {
            (full_w, full_h)
        }
    };
    state.had_scrollbar = scroll_total_h > scroll_view_h;
    state.max_scroll = scroll_total_h.saturating_sub(scroll_view_h);
    state.scroll = state.scroll.min(state.max_scroll);

    // Paint sticky header pinned at viewport_top (never scrolls away).
    if !doc.sticky_top.is_empty() && scroll_top > viewport_top {
        p.set_clip_y(Some((viewport_top, scroll_top)));
        paint_nodes(
            p,
            state,
            &doc.sticky_top,
            content_x,
            viewport_top as i32,
            full_w,
            viewport_top,
            scroll_top,
        );
        if state.scroll > 0 {
            p.rect(
                content_x,
                scroll_top.saturating_sub(4),
                full_w,
                1,
                pal.border,
            );
        }
    }

    p.set_clip_y(Some((scroll_top, viewport_bottom)));

    let cur_y: i32 = scroll_top as i32 - state.scroll as i32;
    paint_nodes_with_heights(
        p,
        state,
        &doc.nodes,
        &node_heights,
        content_x,
        cur_y,
        content_w,
        scroll_top,
        viewport_bottom,
    );
    state.node_heights = node_heights;

    p.set_clip_y(None);

    // Subtle vertical scrollbar only when scrollable content overflows.
    if state.max_scroll > 0 && scroll_view_h > 24 {
        let track_x = RIGHT - 4;
        let thumb_h = ((scroll_view_h as u64 * scroll_view_h as u64) / scroll_total_h.max(1) as u64)
            .clamp(24, scroll_view_h as u64) as u32;
        let travel = scroll_view_h.saturating_sub(thumb_h);
        let thumb_y = scroll_top
            + ((state.scroll as u64 * travel as u64) / state.max_scroll.max(1) as u64) as u32;
        p.rounded_rect(track_x, thumb_y, 4, thumb_h, 2, pal.border_strong);
    }

    if let Some(open) = state.open_select.clone() {
        let found = find_doc_node(doc, &|node| match node {
            UiNode::Select {
                id,
                options,
                selected,
                ..
            } if id == &open.id => Some((options.as_slice(), selected.as_str())),
            _ => None,
        });
        if let Some((options, selected)) = found
            && !options.is_empty()
        {
            paint_select_overlay(
                p,
                state,
                &open,
                options,
                selected,
                viewport_top,
                viewport_bottom,
            );
        } else {
            state.open_select = None;
        }
    }

    if let Some(menu) = state.open_context_menu.clone() {
        if !menu.actions.is_empty() {
            let bounds = paint_context_menu_overlay(p, state, &menu, viewport_top, viewport_bottom);
            state.context_menu_bounds = Some(bounds);
        } else {
            state.open_context_menu = None;
            state.context_menu_bounds = None;
        }
    } else {
        state.context_menu_bounds = None;
    }

    if state.hovered_files && view_h >= 60 && snapshot.capabilities.iter().any(|c| c == "dropzone")
    {
        paint_drop_overlay(p, content_x, viewport_top, full_w, view_h);
    }
}

pub(super) fn measure_doc_height(doc: &UiDocument, width: u32) -> u32 {
    let sticky_h = if doc.sticky_top.is_empty() {
        0
    } else {
        measure_nodes_height(&doc.sticky_top, width) + NODE_GAP
    };
    sticky_h + measure_nodes_height(&doc.nodes, width) + 4
}

fn fill_node_heights(nodes: &[UiNode], width: u32, out: &mut Vec<u32>) -> u32 {
    out.clear();
    out.reserve(nodes.len());
    let mut h = 0u32;
    for (idx, node) in nodes.iter().enumerate() {
        if idx > 0 && !matches!(nodes[idx - 1], UiNode::SectionLabel { .. }) {
            h += NODE_GAP;
        }
        let nh = node_height(node, width);
        out.push(nh);
        h += nh;
    }
    h
}

fn measure_nodes_height(nodes: &[UiNode], width: u32) -> u32 {
    let mut h = 0u32;
    for (idx, node) in nodes.iter().enumerate() {
        if idx > 0 && !matches!(nodes[idx - 1], UiNode::SectionLabel { .. }) {
            h += NODE_GAP;
        }
        h += node_height(node, width);
    }
    h
}

fn column_widths(width: u32, split_pct: u8) -> (u32, u32) {
    let pct = if split_pct == 0 {
        50u32
    } else {
        (split_pct as u32).clamp(30, 70)
    };
    let avail = width.saturating_sub(COL_GAP);
    let left_w = (avail * pct) / 100;
    let right_w = avail.saturating_sub(left_w);
    (left_w, right_w)
}

fn buttons_total_width(buttons: &[UiButton], pad: u32, gap: u32) -> u32 {
    buttons
        .iter()
        .enumerate()
        .map(|(i, b)| button_width(&b.label, pad) + if i > 0 { gap } else { 0 })
        .sum()
}

fn banner_inline_actions(actions: &[UiButton], width: u32) -> bool {
    if actions.is_empty() {
        return false;
    }
    let actions_w = buttons_total_width(actions, 18, 6);
    width >= actions_w + 280
}

fn button_row_lines(buttons: &[UiButton], width: u32) -> u32 {
    if buttons.is_empty() {
        return 1;
    }
    let mut lines = 1u32;
    let mut bx = 0u32;
    for btn in buttons {
        let bw = button_width(&btn.label, 20).min(width);
        if bx > 0 && bx + bw > width {
            lines += 1;
            bx = 0;
        }
        bx += bw + 8;
    }
    lines
}

fn toggle_item_height(item: &UiToggleItem) -> u32 {
    if item.subtitle.is_empty() { 44 } else { 52 }
}

fn list_empty_height(empty_text: &str, empty_detail: &str, width: u32) -> u32 {
    if !empty_detail.is_empty() {
        return 76;
    }
    let text = if empty_text.is_empty() {
        "None yet."
    } else {
        empty_text
    };
    let max_w = width.saturating_sub(28);
    if max_w > 0
        && measure_text(text, SMALL_PX, false) > max_w
        && text.split_whitespace().nth(1).is_some()
    {
        68
    } else {
        48
    }
}

fn node_height(node: &UiNode, width: u32) -> u32 {
    match node {
        UiNode::Toolbar { .. } => TOOLBAR_H,
        UiNode::SectionLabel { .. } => SECTION_HEAD_H,
        UiNode::Banner {
            detail, actions, ..
        } => {
            let base = if detail.is_empty() { 44 } else { 58 };
            if actions.is_empty() || banner_inline_actions(actions, width) {
                base
            } else {
                base + SMALL_BTN_H + 10
            }
        }
        UiNode::ToggleGroup { title, items } => {
            let head = if title.is_empty() { 0 } else { SECTION_HEAD_H };
            let body: u32 = if items.is_empty() {
                44
            } else {
                items.iter().map(toggle_item_height).sum()
            };
            head + body
        }
        UiNode::TextInput { .. } => 60,
        UiNode::PathPicker { .. } => 56,
        UiNode::Select { label, .. } => {
            if label.is_empty() {
                INPUT_H
            } else {
                56
            }
        }
        UiNode::ButtonRow { buttons } => {
            let lines = button_row_lines(buttons, width);
            lines * BUTTON_HEIGHT + (lines.saturating_sub(1)) * 8
        }
        UiNode::Disclosure {
            expanded, children, ..
        } => {
            if *expanded && !children.is_empty() {
                DISCLOSURE_HEADER_H + 10 + measure_nodes_height(children, width)
            } else {
                DISCLOSURE_HEADER_H
            }
        }
        UiNode::List {
            title,
            header_action,
            items,
            empty_text,
            empty_detail,
            compact,
            footer_left,
            footer_right,
            ..
        } => {
            let head = if title.is_empty() && header_action.is_none() {
                0
            } else {
                SECTION_HEAD_H
            };
            let body = if items.is_empty() {
                list_empty_height(empty_text, empty_detail, width)
            } else {
                let row_h = if *compact {
                    COMPACT_LIST_ITEM_H
                } else {
                    LIST_ITEM_H
                };
                (items.len() as u32) * row_h
            };
            let foot = if footer_left.is_empty() && footer_right.is_empty() {
                0
            } else {
                LIST_FOOTER_H
            };
            head + body + foot
        }
        UiNode::Checklist { title, items, .. } => {
            let head = if title.is_empty() { 0 } else { SECTION_HEAD_H };
            head + (items.len().max(1) as u32) * CHECK_ITEM_H + 8
        }
        UiNode::Progress { .. } => 64,
        UiNode::CopyLink { .. } => 56,
        UiNode::Columns {
            left,
            right,
            split_pct,
        } => {
            let (lw, rw) = column_widths(width, *split_pct);
            measure_nodes_height(left, lw).max(measure_nodes_height(right, rw))
        }
    }
}

fn clip_hit(bounds: [u32; 4], top: u32, bottom: u32) -> Option<[u32; 4]> {
    let y0 = bounds[1].max(top);
    let y1 = (bounds[1] + bounds[3]).min(bottom);
    (y1 > y0).then(|| [bounds[0], y0, bounds[2], y1 - y0])
}

fn button_kind(kind: UiButtonKind) -> ButtonKind {
    match kind {
        UiButtonKind::Primary => ButtonKind::Primary,
        UiButtonKind::Secondary => ButtonKind::Secondary,
        UiButtonKind::Danger => ButtonKind::Destructive,
    }
}

fn button_target(btn: &UiButton) -> Target {
    match btn.picker {
        Some(kind) => Target::PathPick {
            id: btn.id.clone(),
            kind,
            initial: String::new(),
        },
        None => Target::Action(btn.id.clone()),
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_nodes_with_heights(
    p: &mut Canvas,
    state: &mut PluginPageState,
    nodes: &[UiNode],
    heights: &[u32],
    x: u32,
    mut cur_y: i32,
    w: u32,
    vtop: u32,
    vbot: u32,
) {
    for (idx, (node, &h)) in nodes.iter().zip(heights.iter()).enumerate() {
        let bottom = cur_y + h as i32;
        if bottom > vtop as i32 && cur_y < vbot as i32 {
            paint_node(p, state, node, x, cur_y, w, h, vtop, vbot);
        }
        let gap = if matches!(node, UiNode::SectionLabel { .. }) && idx + 1 < nodes.len() {
            0
        } else {
            NODE_GAP
        };
        cur_y += h as i32 + gap as i32;
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_nodes(
    p: &mut Canvas,
    state: &mut PluginPageState,
    nodes: &[UiNode],
    x: u32,
    mut cur_y: i32,
    w: u32,
    vtop: u32,
    vbot: u32,
) {
    for (idx, node) in nodes.iter().enumerate() {
        let h = node_height(node, w);
        let bottom = cur_y + h as i32;
        if bottom > vtop as i32 && cur_y < vbot as i32 {
            paint_node(p, state, node, x, cur_y, w, h, vtop, vbot);
        }
        let gap = if matches!(node, UiNode::SectionLabel { .. }) && idx + 1 < nodes.len() {
            0
        } else {
            NODE_GAP
        };
        cur_y += h as i32 + gap as i32;
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_node(
    p: &mut Canvas,
    state: &mut PluginPageState,
    node: &UiNode,
    x: u32,
    y_i32: i32,
    w: u32,
    h: u32,
    vtop: u32,
    vbot: u32,
) {
    if let UiNode::Columns {
        left,
        right,
        split_pct,
    } = node
    {
        let (lw, rw) = column_widths(w, *split_pct);
        paint_nodes(p, state, left, x, y_i32, lw, vtop, vbot);
        paint_nodes(p, state, right, x + lw + COL_GAP, y_i32, rw, vtop, vbot);
        return;
    }

    if let UiNode::Disclosure {
        id,
        title,
        meta,
        expanded,
        children,
    } = node
    {
        let pal = p.palette();
        if y_i32 >= 0 && y_i32 + DISCLOSURE_HEADER_H as i32 > vtop as i32 && y_i32 < vbot as i32 {
            let y = y_i32 as u32;
            let bounds = [x, y, w, DISCLOSURE_HEADER_H];
            let target = Target::Action(id.clone());
            let ctrl = control_state(state, &target, false);
            let bg = if ctrl.pressed {
                pal.secondary_hover
            } else if ctrl.hovered {
                pal.surface_hover
            } else {
                pal.surface
            };
            let border = if ctrl.hovered || *expanded {
                pal.border_strong
            } else {
                pal.border
            };
            p.card(bounds, 8, border, bg);
            draw_chevron(
                p,
                x + 17,
                y + DISCLOSURE_HEADER_H / 2,
                *expanded,
                if ctrl.hovered || *expanded {
                    pal.ink
                } else {
                    pal.muted
                },
            );
            let meta_reserve = if meta.is_empty() {
                0
            } else {
                measure_text(meta, SMALL_PX, false) + 18
            };
            let max_title_w = w.saturating_sub(44 + meta_reserve);
            p.text_bold(
                x + 32,
                y + 10,
                &fit_text_px(title, max_title_w, BODY_PX, true),
                BODY_PX,
                pal.ink,
            );
            if !meta.is_empty() {
                let mw = measure_text(meta, SMALL_PX, false);
                p.text_sized(x + w - 14 - mw, y + 11, meta, SMALL_PX, false, pal.muted);
            }
            if let Some(hb) = clip_hit(bounds, vtop, vbot) {
                state.hit_targets.push((hb, target));
            }
        }
        if *expanded && !children.is_empty() {
            paint_nodes(
                p,
                state,
                children,
                x,
                y_i32 + DISCLOSURE_HEADER_H as i32 + 10,
                w,
                vtop,
                vbot,
            );
        }
        return;
    }

    let pal = p.palette();
    let Some(y) = (y_i32 >= 0).then_some(y_i32 as u32) else {
        if y_i32 + h as i32 <= vtop as i32 {
            return;
        }
        paint_scrolled_node(p, state, node, x, y_i32, w, vtop, vbot);
        return;
    };

    match node {
        UiNode::Toolbar {
            segments,
            meta,
            actions,
        } => {
            let mut left_end = x;
            if !segments.is_empty() {
                let seg_widths: Vec<u32> = segments
                    .iter()
                    .map(|s| button_width(&s.label, 24))
                    .collect();
                let track_w: u32 = seg_widths.iter().sum::<u32>()
                    + 6
                    + (segments.len().saturating_sub(1) as u32) * 2;
                p.card([x, y, track_w, TOOLBAR_H], 8, pal.border, pal.secondary);
                let mut sx = x + 3;
                for (seg, sw) in segments.iter().zip(seg_widths) {
                    let bounds = [sx, y + 3, sw, TOOLBAR_H - 6];
                    let target = Target::Action(seg.id.clone());
                    let ctrl = control_state(state, &target, false);
                    if seg.active {
                        let bdr = if pal.dark {
                            pal.border_strong
                        } else {
                            pal.border
                        };
                        p.card(bounds, 6, bdr, pal.surface);
                    } else if ctrl.hovered || ctrl.pressed {
                        let fill = if ctrl.pressed {
                            pal.secondary_pressed
                        } else {
                            pal.secondary_hover
                        };
                        p.rounded_rect(bounds[0], bounds[1], bounds[2], bounds[3], 6, fill);
                    }
                    let ink = if seg.active || ctrl.hovered {
                        pal.ink
                    } else {
                        pal.muted
                    };
                    let lw = measure_text(&seg.label, BODY_PX, seg.active);
                    p.text_sized(
                        sx + sw.saturating_sub(lw) / 2,
                        y + 9,
                        &seg.label,
                        BODY_PX,
                        seg.active,
                        ink,
                    );
                    if let Some(hb) = clip_hit(bounds, vtop, vbot) {
                        state.hit_targets.push((hb, target));
                    }
                    sx += sw + 2;
                }
                left_end = x + track_w + 8;
            }

            let mut right_edge = x + w;
            for btn in actions.iter().rev() {
                let bw = button_width(&btn.label, 20);
                if right_edge < left_end + bw + 8 {
                    break;
                }
                let bx = right_edge - bw;
                let bounds = [bx, y + 1, bw, 32];
                let target = button_target(btn);
                p.button_styled(
                    bounds,
                    &btn.label,
                    button_kind(btn.kind),
                    control_state(state, &target, btn.disabled),
                );
                if !btn.disabled
                    && let Some(hb) = clip_hit(bounds, vtop, vbot)
                {
                    state.hit_targets.push((hb, target));
                }
                right_edge = bx.saturating_sub(8);
            }

            if !meta.is_empty() && right_edge > left_end + 48 {
                let max_w = right_edge.saturating_sub(left_end + 8);
                let line = fit_text_px(meta, max_w, SMALL_PX, false);
                let meta_x = if actions.is_empty() {
                    let mw = measure_text(&line, SMALL_PX, false);
                    right_edge.saturating_sub(mw + 2)
                } else {
                    left_end + 6
                };
                p.text_sized(meta_x, y + 10, &line, SMALL_PX, false, pal.muted);
            }
        }
        UiNode::SectionLabel { title } => {
            p.text_bold(
                x + 2,
                y + 5,
                &fit_text_px(title, w.saturating_sub(4), SMALL_PX, true),
                SMALL_PX,
                pal.muted,
            );
        }
        UiNode::Banner {
            tone,
            title,
            detail,
            actions,
        } => {
            let (bg, border, dot, dot_halo, detail_fg, fg) = tone_to_badge(*tone).colors(pal.dark);
            p.card([x, y, w, h], 8, border, bg);
            let inline = banner_inline_actions(actions, w);
            let dot_cx = x as f32 + 16.0;
            let dot_cy = y as f32 + if detail.is_empty() { 22.0 } else { 20.0 };
            if let Some(halo) = dot_halo {
                p.circle(dot_cx, dot_cy, 5.0, halo);
            }
            p.circle(dot_cx, dot_cy, 3.0, dot);

            let mut text_right = x + w - 14;
            if inline {
                let mut rx = x + w - 12;
                let by = y + (h.saturating_sub(SMALL_BTN_H)) / 2;
                for btn in actions.iter().rev() {
                    let bw = button_width(&btn.label, 18);
                    let bx = rx.saturating_sub(bw);
                    let bounds = [bx, by, bw, SMALL_BTN_H];
                    let target = button_target(btn);
                    p.button_styled(
                        bounds,
                        &btn.label,
                        button_kind(btn.kind),
                        control_state(state, &target, btn.disabled),
                    );
                    if !btn.disabled
                        && let Some(hb) = clip_hit(bounds, vtop, vbot)
                    {
                        state.hit_targets.push((hb, target));
                    }
                    rx = bx.saturating_sub(6);
                }
                text_right = rx.saturating_sub(8);
            }

            let text_x = x + 28;
            let max_w = text_right.saturating_sub(text_x);
            p.text_bold(
                text_x,
                y + 11,
                &fit_text_px(title, max_w, BODY_PX, true),
                BODY_PX,
                fg,
            );
            if !detail.is_empty() {
                p.text_sized(
                    text_x,
                    y + 32,
                    &fit_text_px(detail, max_w, SMALL_PX, false),
                    SMALL_PX,
                    false,
                    detail_fg,
                );
            }

            if !actions.is_empty() && !inline {
                let mut bx = text_x;
                let by = y + h - SMALL_BTN_H - 10;
                for btn in actions {
                    let bw = button_width(&btn.label, 18);
                    if bx + bw > x + w - 12 {
                        break;
                    }
                    let bounds = [bx, by, bw, SMALL_BTN_H];
                    let target = button_target(btn);
                    p.button_styled(
                        bounds,
                        &btn.label,
                        button_kind(btn.kind),
                        control_state(state, &target, btn.disabled),
                    );
                    if !btn.disabled
                        && let Some(hb) = clip_hit(bounds, vtop, vbot)
                    {
                        state.hit_targets.push((hb, target));
                    }
                    bx += bw + 6;
                }
            }
        }
        UiNode::ToggleGroup { title, items } => {
            let mut ly = y;
            if !title.is_empty() {
                p.text_bold(
                    x + 2,
                    ly + 5,
                    &fit_text_px(title, w.saturating_sub(4), SMALL_PX, true),
                    SMALL_PX,
                    pal.muted,
                );
                ly += SECTION_HEAD_H;
            }
            let card_h = h.saturating_sub(ly - y);
            p.card([x, ly, w, card_h], 8, pal.border, pal.surface);
            let mut ry = ly;
            for (idx, item) in items.iter().enumerate() {
                let rh = toggle_item_height(item);
                if ry + rh <= vtop {
                    ry += rh;
                    continue;
                }
                if ry >= vbot {
                    break;
                }
                if idx > 0 {
                    p.rect(x + 14, ry, w.saturating_sub(28), 1, pal.border);
                }
                paint_toggle_row(
                    p,
                    state,
                    &item.id,
                    &item.label,
                    &item.subtitle,
                    item.checked,
                    x,
                    ry,
                    w,
                    rh,
                    vtop,
                    vbot,
                );
                ry += rh;
            }
        }
        UiNode::TextInput {
            id,
            label,
            value,
            placeholder,
            masked,
            submit_label,
        } => {
            p.text_bold(
                x + 2,
                y + 1,
                &fit_text_px(label, w.saturating_sub(4), SMALL_PX, true),
                SMALL_PX,
                pal.muted,
            );
            let field_y = y + 22;
            let submit_text = submit_label.as_deref().unwrap_or("Save");
            let btn_w = button_width(submit_text, 20);
            let field_w = w.saturating_sub(btn_w + 8);
            let field_bounds = [x, field_y, field_w, INPUT_H];
            let focused = state.focused_input.as_deref() == Some(id.as_str());
            let columns = ((field_w.saturating_sub(20)) / 8).max(4) as usize;
            let text_x = x + 10;
            let input_target = Target::InputBox {
                id: id.clone(),
                masked: *masked,
                text_x,
                columns,
            };
            let hovered = state.hovered.as_ref() == Some(&input_target);
            let border = if focused {
                pal.focus
            } else if hovered {
                pal.border_strong
            } else {
                pal.border
            };
            p.card(field_bounds, 6, border, pal.surface);
            let current = state.drafts.get(id).unwrap_or(value);
            if current.is_empty() && !focused {
                p.text_sized(
                    text_x,
                    field_y + 9,
                    &fit_text_px(placeholder, field_w.saturating_sub(20), BODY_PX, false),
                    BODY_PX,
                    false,
                    pal.muted,
                );
            } else if focused {
                let edit = state
                    .edits
                    .entry(id.clone())
                    .or_insert_with(|| TextEdit::at_end(current));
                let (vis, caret_col) = edit.visible(current, columns, *masked);
                p.text_sized(text_x, field_y + 9, &vis, BODY_PX, false, pal.ink);
                let prefix: String = vis.chars().take(caret_col as usize).collect();
                let cx = text_x + measure_text(&prefix, BODY_PX, false);
                p.rect(cx, field_y + 7, 2, INPUT_H - 14, pal.focus);
            } else {
                let mut tmp_edit = TextEdit::at_end(current);
                let (vis, _) = tmp_edit.visible(current, columns, *masked);
                p.text_sized(text_x, field_y + 9, &vis, BODY_PX, false, pal.ink);
            }
            if let Some(hb) = clip_hit(field_bounds, vtop, vbot) {
                state.hit_targets.push((hb, input_target));
            }
            let btn_bounds = [x + field_w + 8, field_y, btn_w, INPUT_H];
            let sub_target = Target::InputSubmit(id.clone());
            p.button_styled(
                btn_bounds,
                submit_text,
                ButtonKind::Secondary,
                control_state(state, &sub_target, false),
            );
            if let Some(hb) = clip_hit(btn_bounds, vtop, vbot) {
                state.hit_targets.push((hb, sub_target));
            }
        }
        UiNode::PathPicker {
            id,
            label,
            value,
            kind,
            button_label,
        } => {
            p.card([x, y, w, h], 8, pal.border, pal.surface);
            let btn_text = button_label.as_deref().unwrap_or(match kind {
                PickerKind::Files => "Choose files",
                PickerKind::Folder => "Choose folder",
            });
            let btn_w = button_width(btn_text, 20);
            let btn_x = x + w - 12 - btn_w;
            let btn_y = y + (h.saturating_sub(30)) / 2;
            let btn_bounds = [btn_x, btn_y, btn_w, 30];
            let target = Target::PathPick {
                id: id.clone(),
                kind: *kind,
                initial: value.clone(),
            };
            p.button_styled(
                btn_bounds,
                btn_text,
                ButtonKind::Secondary,
                control_state(state, &target, false),
            );
            if let Some(hb) = clip_hit(btn_bounds, vtop, vbot) {
                state.hit_targets.push((hb, target));
            }
            let max_w = btn_x.saturating_sub(x + 24);
            p.text_bold(
                x + 14,
                y + 9,
                &fit_text_px(label, max_w, BODY_PX, true),
                BODY_PX,
                pal.ink,
            );
            let shown = if value.is_empty() {
                "Not selected"
            } else {
                value.as_str()
            };
            p.text_sized(
                x + 14,
                y + 30,
                &fit_text_px(shown, max_w, SMALL_PX, false),
                SMALL_PX,
                false,
                pal.muted,
            );
        }
        UiNode::Select {
            id,
            label,
            options,
            selected,
        } => {
            let field_y = if label.is_empty() {
                y
            } else {
                p.text_bold(
                    x + 2,
                    y + 1,
                    &fit_text_px(label, w.saturating_sub(4), SMALL_PX, true),
                    SMALL_PX,
                    pal.muted,
                );
                y + 22
            };
            let field_bounds = [x, field_y, w, INPUT_H];
            let is_open = state.open_select.as_ref().is_some_and(|s| s.id == *id);
            if let Some(open) = state.open_select.as_mut()
                && open.id == *id
            {
                open.anchor = field_bounds;
            }
            let target = Target::SelectToggle {
                id: id.clone(),
                anchor: field_bounds,
            };
            let ctrl = control_state(state, &target, false);
            let bg = if ctrl.pressed {
                pal.secondary_hover
            } else if ctrl.hovered {
                pal.surface_hover
            } else {
                pal.surface
            };
            let border = if is_open {
                pal.focus
            } else if ctrl.hovered {
                pal.border_strong
            } else {
                pal.border
            };
            p.card(field_bounds, 6, border, bg);
            let display = options
                .iter()
                .find(|opt| opt.id == *selected)
                .map(|opt| opt.label.as_str())
                .unwrap_or_else(|| {
                    if selected.is_empty() {
                        "Select..."
                    } else {
                        selected.as_str()
                    }
                });
            let text_color = if options.iter().any(|opt| opt.id == *selected) {
                pal.ink
            } else {
                pal.muted
            };
            p.text_sized(
                x + 10,
                field_y + 9,
                &fit_text_px(display, w.saturating_sub(34), BODY_PX, false),
                BODY_PX,
                false,
                text_color,
            );
            draw_select_chevron(
                p,
                x + w.saturating_sub(15),
                field_y + INPUT_H / 2,
                is_open,
                if is_open || ctrl.hovered {
                    pal.ink
                } else {
                    pal.muted
                },
            );
            if let Some(hb) = clip_hit(field_bounds, vtop, vbot) {
                state.hit_targets.push((hb, target));
            }
        }
        UiNode::ButtonRow { buttons } => {
            let mut bx = x;
            let mut by = y;
            for btn in buttons {
                let bw = button_width(&btn.label, 20).min(w);
                if bx > x && bx + bw > x + w {
                    bx = x;
                    by += BUTTON_HEIGHT + 8;
                }
                let bounds = [bx, by, bw, BUTTON_HEIGHT];
                let target = button_target(btn);
                p.button_styled(
                    bounds,
                    &btn.label,
                    button_kind(btn.kind),
                    control_state(state, &target, btn.disabled),
                );
                if !btn.disabled
                    && let Some(hb) = clip_hit(bounds, vtop, vbot)
                {
                    state.hit_targets.push((hb, target));
                }
                bx += bw + 8;
            }
        }
        UiNode::List {
            id,
            title,
            header_action,
            selectable,
            selected,
            empty_text,
            empty_detail,
            compact,
            items,
            footer_left,
            footer_right,
        } => {
            let mut ly = y;
            if !title.is_empty() || header_action.is_some() {
                let mut title_max = w.saturating_sub(4);
                if let Some(btn) = header_action {
                    let bw = button_width(&btn.label, 14);
                    let bx = x + w - bw;
                    let bounds = [bx, ly, bw, 22];
                    let target = button_target(btn);
                    p.button_styled(
                        bounds,
                        &btn.label,
                        button_kind(btn.kind),
                        control_state(state, &target, btn.disabled),
                    );
                    if !btn.disabled
                        && let Some(hb) = clip_hit(bounds, vtop, vbot)
                    {
                        state.hit_targets.push((hb, target));
                    }
                    title_max = bx.saturating_sub(x + 10);
                }
                if !title.is_empty() {
                    p.text_bold(
                        x + 2,
                        ly + 5,
                        &fit_text_px(title, title_max, SMALL_PX, true),
                        SMALL_PX,
                        pal.muted,
                    );
                }
                ly += SECTION_HEAD_H;
            }
            let card_h = h.saturating_sub(ly - y);
            let has_footer = !footer_left.is_empty() || !footer_right.is_empty();
            let footer_h = if has_footer { LIST_FOOTER_H } else { 0 };
            let body_h = card_h.saturating_sub(footer_h);
            p.card([x, ly, w, card_h], 8, pal.border, pal.surface);

            if items.is_empty() {
                if !empty_detail.is_empty() {
                    let title_fit = fit_text_px(empty_text, w.saturating_sub(28), BODY_PX, true);
                    let detail_fit =
                        fit_text_px(empty_detail, w.saturating_sub(28), SMALL_PX, false);
                    let tw = measure_text(&title_fit, BODY_PX, true);
                    let dw = measure_text(&detail_fit, SMALL_PX, false);
                    let start_y = ly + body_h.saturating_sub(36) / 2;
                    p.text_bold(
                        x + w.saturating_sub(tw) / 2,
                        start_y,
                        &title_fit,
                        BODY_PX,
                        pal.ink,
                    );
                    p.text_sized(
                        x + w.saturating_sub(dw) / 2,
                        start_y + 21,
                        &detail_fit,
                        SMALL_PX,
                        false,
                        pal.muted,
                    );
                } else {
                    let text = if empty_text.is_empty() {
                        "None yet."
                    } else {
                        empty_text.as_str()
                    };
                    let lines = wrap_lines(text, w.saturating_sub(28), SMALL_PX, 2);
                    let total_text_h = (lines.len() as u32) * 18;
                    let start_y = ly + body_h.saturating_sub(total_text_h) / 2;
                    for (i, line) in lines.iter().enumerate() {
                        p.text_sized(
                            x + 14,
                            start_y + i as u32 * 18,
                            line,
                            SMALL_PX,
                            false,
                            pal.muted,
                        );
                    }
                }
            } else {
                let row_h = if *compact {
                    COMPACT_LIST_ITEM_H
                } else {
                    LIST_ITEM_H
                };
                for (idx, item) in items.iter().enumerate() {
                    let iy = ly + idx as u32 * row_h;
                    if iy + row_h <= vtop {
                        continue;
                    }
                    if iy >= vbot {
                        break;
                    }
                    if idx > 0 {
                        p.rect(x + 12, iy, w.saturating_sub(24), 1, pal.border);
                    }
                    paint_list_item(
                        p,
                        state,
                        id,
                        item,
                        *selectable,
                        selected.as_deref() == Some(item.id.as_str()),
                        *compact,
                        x,
                        iy,
                        w,
                        row_h,
                        vtop,
                        vbot,
                    );
                }
            }

            if has_footer {
                paint_list_footer(
                    p,
                    state,
                    footer_left,
                    footer_right,
                    x,
                    ly + body_h,
                    w,
                    footer_h,
                    vtop,
                    vbot,
                );
            }
        }
        UiNode::Checklist { id, title, items } => {
            let mut ly = y;
            if !title.is_empty() {
                p.text_bold(
                    x + 2,
                    ly + 2,
                    &fit_text_px(title, w.saturating_sub(4), SMALL_PX, true),
                    SMALL_PX,
                    pal.muted,
                );
                ly += SECTION_HEAD_H;
            }
            let card_h = (items.len().max(1) as u32) * CHECK_ITEM_H + 8;
            p.card([x, ly, w, card_h], 8, pal.border, pal.surface);
            if items.is_empty() {
                p.text_sized(x + 14, ly + 12, "No items.", SMALL_PX, false, pal.muted);
                return;
            }
            for (idx, item) in items.iter().enumerate() {
                let iy = ly + 4 + idx as u32 * CHECK_ITEM_H;
                if iy + CHECK_ITEM_H <= vtop {
                    continue;
                }
                if iy >= vbot {
                    break;
                }
                let target = Target::ChecklistToggle {
                    list_id: id.clone(),
                    item_id: item.id.clone(),
                };
                if state.hovered.as_ref() == Some(&target) {
                    p.rounded_rect(
                        x + 4,
                        iy + 1,
                        w.saturating_sub(8),
                        CHECK_ITEM_H - 2,
                        6,
                        pal.surface_hover,
                    );
                }
                let box_x = x + 14;
                let box_y = iy + (CHECK_ITEM_H.saturating_sub(16)) / 2;
                draw_checkbox(p, box_x, box_y, item.checked);
                let meta_w = if item.meta.is_empty() {
                    0
                } else {
                    measure_text(&item.meta, SMALL_PX, false) + 16
                };
                let max_w = w.saturating_sub(48 + meta_w);
                p.text_sized(
                    box_x + 24,
                    iy + 9,
                    &fit_text_px(&item.label, max_w, BODY_PX, false),
                    BODY_PX,
                    false,
                    pal.ink,
                );
                if !item.meta.is_empty() {
                    let mw = measure_text(&item.meta, SMALL_PX, false);
                    p.text_sized(
                        x + w - 14 - mw,
                        iy + 10,
                        &item.meta,
                        SMALL_PX,
                        false,
                        pal.muted,
                    );
                }
                let row_bounds = [x + 4, iy, w.saturating_sub(8), CHECK_ITEM_H];
                if let Some(hb) = clip_hit(row_bounds, vtop, vbot) {
                    state.hit_targets.push((hb, target));
                }
            }
        }
        UiNode::Progress {
            label,
            detail,
            fraction,
            cancel_action_id,
        } => {
            p.card([x, y, w, h], 8, pal.border, pal.surface);
            let mut right_edge = x + w - 14;
            if let Some(cid) = cancel_action_id {
                let bw = button_width("Cancel", 18);
                let bx = right_edge.saturating_sub(bw);
                let by = y + (h.saturating_sub(30)) / 2;
                let bounds = [bx, by, bw, 30];
                let target = Target::Action(cid.clone());
                p.button_styled(
                    bounds,
                    "Cancel",
                    ButtonKind::Destructive,
                    control_state(state, &target, false),
                );
                if let Some(hb) = clip_hit(bounds, vtop, vbot) {
                    state.hit_targets.push((hb, target));
                }
                right_edge = bx.saturating_sub(14);
            }
            let bar_w = right_edge.saturating_sub(x + 14);
            let pct = (fraction.clamp(0.0, 1.0) * 100.0).round() as u32;
            let meta = if detail.is_empty() {
                format!("{pct}%")
            } else {
                format!("{detail} · {pct}%")
            };
            let meta_w = measure_text(&meta, SMALL_PX, false);
            let label_max = bar_w.saturating_sub(meta_w + 12);
            p.text_bold(
                x + 14,
                y + 12,
                &fit_text_px(label, label_max, BODY_PX, true),
                BODY_PX,
                pal.ink,
            );
            p.text_sized(
                x + 14 + bar_w.saturating_sub(meta_w),
                y + 13,
                &meta,
                SMALL_PX,
                false,
                pal.muted,
            );
            let bar_y = y + 40;
            p.rounded_rect(x + 14, bar_y, bar_w, 8, 4, pal.border);
            let fill_w = ((bar_w as f32) * fraction.clamp(0.0, 1.0)).round() as u32;
            if fill_w > 0 {
                p.rounded_rect(x + 14, bar_y, fill_w.max(6).min(bar_w), 8, 4, pal.focus);
            }
        }
        UiNode::CopyLink { label, url } => {
            p.card([x, y, w, h], 8, pal.border, pal.surface);
            let open_w = button_width("Open", 16);
            let copy_w = button_width("Copy", 16);
            let open_x = x + w - 12 - open_w;
            let copy_x = open_x.saturating_sub(copy_w + 6);
            let by = y + (h.saturating_sub(SMALL_BTN_H)) / 2;

            let copy_bounds = [copy_x, by, copy_w, SMALL_BTN_H];
            let copy_target = Target::CopyLink(url.clone());
            p.button_styled(
                copy_bounds,
                "Copy",
                ButtonKind::Secondary,
                control_state(state, &copy_target, false),
            );
            if let Some(hb) = clip_hit(copy_bounds, vtop, vbot) {
                state.hit_targets.push((hb, copy_target));
            }

            let open_bounds = [open_x, by, open_w, SMALL_BTN_H];
            let open_target = Target::OpenLink(url.clone());
            p.button_styled(
                open_bounds,
                "Open",
                ButtonKind::Secondary,
                control_state(state, &open_target, false),
            );
            if let Some(hb) = clip_hit(open_bounds, vtop, vbot) {
                state.hit_targets.push((hb, open_target));
            }

            let max_w = copy_x.saturating_sub(x + 22);
            p.text_bold(
                x + 14,
                y + 9,
                &fit_text_px(label, max_w, BODY_PX, true),
                BODY_PX,
                pal.ink,
            );
            p.text_sized(
                x + 14,
                y + 30,
                &fit_text_px(url, max_w, SMALL_PX, false),
                SMALL_PX,
                false,
                pal.focus,
            );
        }
        UiNode::Columns { .. } | UiNode::Disclosure { .. } => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_toggle_row(
    p: &mut Canvas,
    state: &mut PluginPageState,
    id: &str,
    label: &str,
    subtitle: &str,
    checked: bool,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    vtop: u32,
    vbot: u32,
) {
    let pal = p.palette();
    let tw = TOGGLE_W + 4;
    let tx = x + w - 14 - tw;
    let ty = y + (h.saturating_sub(BUTTON_HEIGHT)) / 2;
    let bounds = [tx, ty, tw, BUTTON_HEIGHT];
    let target = Target::Toggle(id.to_owned(), !checked);
    let ctrl = control_state(state, &target, false);
    p.toggle_switch(bounds, checked, ctrl);
    if let Some(hb) = clip_hit(bounds, vtop, vbot) {
        state.hit_targets.push((hb, target));
    }
    let max_w = tx.saturating_sub(x + 24);
    let ly = if subtitle.is_empty() {
        y + (h.saturating_sub(18)) / 2
    } else {
        y + 8
    };
    p.text_bold(
        x + 14,
        ly,
        &fit_text_px(label, max_w, BODY_PX, true),
        BODY_PX,
        pal.ink,
    );
    if !subtitle.is_empty() {
        p.text_sized(
            x + 14,
            ly + 20,
            &fit_text_px(subtitle, max_w, SMALL_PX, false),
            SMALL_PX,
            false,
            pal.muted,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_list_item(
    p: &mut Canvas,
    state: &mut PluginPageState,
    list_id: &str,
    item: &UiListItem,
    selectable: bool,
    is_selected: bool,
    compact: bool,
    x: u32,
    iy: u32,
    w: u32,
    row_h: u32,
    vtop: u32,
    vbot: u32,
) {
    let pal = p.palette();
    let select_target = selectable.then(|| Target::ListSelect(list_id.to_owned(), item.id.clone()));
    let is_hovered = select_target
        .as_ref()
        .is_some_and(|t| state.hovered.as_ref() == Some(t));
    let row_bg = if is_selected {
        pal.accent_bg
    } else if is_hovered {
        pal.surface_hover
    } else {
        pal.surface
    };
    if is_selected || is_hovered {
        p.rounded_rect(x + 3, iy + 3, w.saturating_sub(6), row_h - 6, 6, row_bg);
    }

    let mut right_edge = x + w - 10;
    if !item.actions.is_empty() {
        let bh = if compact { 24 } else { 26 };
        let by = iy + (row_h.saturating_sub(bh)) / 2;
        for btn in item.actions.iter().rev() {
            let bw = if btn.icon.is_some() && btn.label.is_empty() {
                bh
            } else {
                button_width(&btn.label, if compact { 12 } else { 14 })
            };
            let bx = right_edge.saturating_sub(bw);
            let bounds = [bx, by, bw, bh];
            let target = button_target(btn);
            let ctrl = control_state(state, &target, btn.disabled);
            if let Some(icon) = btn.icon
                && btn.label.is_empty()
            {
                paint_icon_button(p, bounds, icon, btn.kind, ctrl);
            } else {
                p.button_styled(bounds, &btn.label, button_kind(btn.kind), ctrl);
            }
            if !btn.disabled
                && let Some(hb) = clip_hit(bounds, vtop, vbot)
            {
                state.hit_targets.push((hb, target));
            }
            right_edge = bx.saturating_sub(5);
        }
        right_edge = right_edge.saturating_sub(3);
    } else if let (Some(aid), Some(alabel)) = (&item.action_id, &item.action_label) {
        let bh = if compact { 24 } else { SMALL_BTN_H };
        let pad = if compact { 14 } else { 16 };
        let bw = button_width(alabel, pad);
        let bx = right_edge.saturating_sub(bw);
        let by = iy + (row_h.saturating_sub(bh)) / 2;
        let bounds = [bx, by, bw, bh];
        let target = Target::Action(aid.clone());
        p.button_styled(
            bounds,
            alabel,
            ButtonKind::Secondary,
            control_state(state, &target, false),
        );
        if let Some(hb) = clip_hit(bounds, vtop, vbot) {
            state.hit_targets.push((hb, target));
        }
        right_edge = bx.saturating_sub(8);
    }
    if let Some(badge) = item.badge.as_deref().filter(|s| !s.is_empty()) {
        let pw = Canvas::pill_tone_width(badge);
        let px = right_edge.saturating_sub(pw);
        let py = iy + (row_h.saturating_sub(24)) / 2;
        let badge_tone = match item.badge_tone {
            Some(tone) => tone_to_badge(tone),
            None if is_selected => BadgeTone::Accent,
            None => BadgeTone::Muted,
        };
        let badge_bounds = [px, py, pw, 24];
        if let Some(action_id) = &item.badge_action_id {
            let target = Target::Action(action_id.clone());
            let hovered =
                state.hovered.as_ref() == Some(&target) || state.pressed.as_ref() == Some(&target);
            p.pill_tone_interactive(px, py, badge, badge_tone, hovered);
            if let Some(hb) = clip_hit(badge_bounds, vtop, vbot) {
                state.hit_targets.push((hb, target));
            }
        } else {
            p.pill_tone(px, py, badge, badge_tone);
        }
        right_edge = px.saturating_sub(8);
    }

    let text_x = if selectable {
        let cx = x as f32 + 21.0;
        let cy = iy as f32 + row_h as f32 * 0.5;
        if is_selected {
            p.circle(cx, cy, 7.0, pal.focus);
            p.circle(cx, cy, 2.8, pal.on_primary);
        } else {
            p.circle(cx, cy, 7.0, pal.border_strong);
            p.circle(cx, cy, 5.4, row_bg);
        }
        x + 36
    } else {
        x + 14
    };

    let star_reserve = if item.favorite { 14 } else { 0 };
    let max_w = right_edge.saturating_sub(text_x + 6 + star_reserve);
    if compact {
        let sub_w = if item.subtitle.is_empty() {
            0
        } else {
            measure_text(&item.subtitle, SMALL_PX, false) + 12
        };
        let title_max = max_w.saturating_sub(sub_w);
        let fitted = fit_text_px(&item.title, title_max, BODY_PX, false);
        p.text_sized(text_x, iy + 10, &fitted, BODY_PX, false, pal.ink);
        if !item.subtitle.is_empty() {
            let sw = measure_text(&item.subtitle, SMALL_PX, false);
            p.text_sized(
                right_edge.saturating_sub(sw + 4),
                iy + 11,
                &item.subtitle,
                SMALL_PX,
                false,
                pal.muted,
            );
        }
    } else {
        let ty = if item.subtitle.is_empty() {
            iy + (row_h.saturating_sub(18)) / 2
        } else {
            iy + 9
        };
        let fitted = fit_text_px(&item.title, max_w, BODY_PX, true);
        p.text_bold(text_x, ty, &fitted, BODY_PX, pal.ink);
        if item.favorite {
            let tw = measure_text(&fitted, BODY_PX, true);
            let star_col = if pal.dark { 0xfbbf24 } else { 0xd97706 };
            draw_star(p, text_x + tw + 9, ty + 8, star_col);
        }
        if !item.subtitle.is_empty() {
            p.text_sized(
                text_x,
                ty + 21,
                &fit_text_px(&item.subtitle, max_w + star_reserve, SMALL_PX, false),
                SMALL_PX,
                false,
                pal.muted,
            );
        }
    }

    if !item.context_actions.is_empty() {
        let full_row = [x + 3, iy + 3, w.saturating_sub(6), row_h - 6];
        if let Some(hb) = clip_hit(full_row, vtop, vbot) {
            state
                .context_targets
                .push((hb, item.context_actions.clone()));
        }
    }

    if let Some(target) = select_target {
        let row_bounds = [x + 3, iy + 3, right_edge.saturating_sub(x + 3), row_h - 6];
        if let Some(hb) = clip_hit(row_bounds, vtop, vbot) {
            state.hit_targets.push((hb, target));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_list_footer(
    p: &mut Canvas,
    state: &mut PluginPageState,
    footer_left: &[UiButton],
    footer_right: &[UiButton],
    x: u32,
    fy: u32,
    w: u32,
    footer_h: u32,
    vtop: u32,
    vbot: u32,
) {
    let pal = p.palette();
    p.rounded_rect(
        x + 1,
        fy,
        w.saturating_sub(2),
        footer_h - 1,
        7,
        pal.surface_hover,
    );
    p.rect(x + 1, fy, w.saturating_sub(2), 6, pal.surface_hover);
    p.rect(x + 1, fy, w.saturating_sub(2), 1, pal.border);

    let by = fy + (footer_h.saturating_sub(SMALL_BTN_H)) / 2;
    let mut rx = x + w - 10;
    for btn in footer_right.iter().rev() {
        let bw = button_width(&btn.label, 14).min(w.saturating_sub(20));
        if rx < x + 10 + bw {
            break;
        }
        let bx = rx - bw;
        let bounds = [bx, by, bw, SMALL_BTN_H];
        let target = button_target(btn);
        p.button_styled(
            bounds,
            &btn.label,
            button_kind(btn.kind),
            control_state(state, &target, btn.disabled),
        );
        if !btn.disabled
            && let Some(hb) = clip_hit(bounds, vtop, vbot)
        {
            state.hit_targets.push((hb, target));
        }
        rx = bx.saturating_sub(6);
    }

    let mut lx = x + 10;
    for btn in footer_left {
        let bw = button_width(&btn.label, 14);
        if lx + bw > rx {
            break;
        }
        let bounds = [lx, by, bw, SMALL_BTN_H];
        let target = button_target(btn);
        p.button_styled(
            bounds,
            &btn.label,
            button_kind(btn.kind),
            control_state(state, &target, btn.disabled),
        );
        if !btn.disabled
            && let Some(hb) = clip_hit(bounds, vtop, vbot)
        {
            state.hit_targets.push((hb, target));
        }
        lx += bw + 6;
    }
}

/// Handle a tall container node whose top scrolled above y = 0.
#[allow(clippy::too_many_arguments)]
fn paint_scrolled_node(
    p: &mut Canvas,
    state: &mut PluginPageState,
    node: &UiNode,
    x: u32,
    y_i32: i32,
    w: u32,
    vtop: u32,
    vbot: u32,
) {
    let pal = p.palette();
    match node {
        UiNode::ToggleGroup { title, items } => {
            let head = if title.is_empty() {
                0
            } else {
                SECTION_HEAD_H as i32
            };
            let mut ry_i32 = y_i32 + head;
            for (idx, item) in items.iter().enumerate() {
                let rh = toggle_item_height(item);
                if ry_i32 + rh as i32 > vtop as i32 && ry_i32 < vbot as i32 && ry_i32 >= 0 {
                    let ry = ry_i32 as u32;
                    p.rect(x, ry, w, rh, pal.surface);
                    if idx > 0 {
                        p.rect(x + 14, ry, w.saturating_sub(28), 1, pal.border);
                    }
                    paint_toggle_row(
                        p,
                        state,
                        &item.id,
                        &item.label,
                        &item.subtitle,
                        item.checked,
                        x,
                        ry,
                        w,
                        rh,
                        vtop,
                        vbot,
                    );
                }
                ry_i32 += rh as i32;
            }
        }
        UiNode::List {
            id,
            title,
            header_action,
            selectable,
            selected,
            compact,
            items,
            footer_left,
            footer_right,
            ..
        } => {
            let head = if title.is_empty() && header_action.is_none() {
                0
            } else {
                SECTION_HEAD_H as i32
            };
            let row_h = if *compact {
                COMPACT_LIST_ITEM_H
            } else {
                LIST_ITEM_H
            };
            let ly_i32 = y_i32 + head;
            for (idx, item) in items.iter().enumerate() {
                let iy_i32 = ly_i32 + (idx as i32) * (row_h as i32);
                if iy_i32 + row_h as i32 <= vtop as i32 || iy_i32 >= vbot as i32 || iy_i32 < 0 {
                    continue;
                }
                let iy = iy_i32 as u32;
                p.rect(x, iy, w, row_h, pal.surface);
                p.rect(x + 12, iy, w.saturating_sub(24), 1, pal.border);
                paint_list_item(
                    p,
                    state,
                    id,
                    item,
                    *selectable,
                    selected.as_deref() == Some(item.id.as_str()),
                    *compact,
                    x,
                    iy,
                    w,
                    row_h,
                    vtop,
                    vbot,
                );
            }
            let has_footer = !footer_left.is_empty() || !footer_right.is_empty();
            if has_footer {
                let fy_i32 = ly_i32 + (items.len() as i32) * (row_h as i32);
                if fy_i32 >= 0
                    && fy_i32 < vbot as i32
                    && fy_i32 + LIST_FOOTER_H as i32 > vtop as i32
                {
                    paint_list_footer(
                        p,
                        state,
                        footer_left,
                        footer_right,
                        x,
                        fy_i32 as u32,
                        w,
                        LIST_FOOTER_H,
                        vtop,
                        vbot,
                    );
                }
            }
        }
        UiNode::Checklist { id, title, items } => {
            let head = if title.is_empty() {
                0
            } else {
                SECTION_HEAD_H as i32
            };
            let ly_i32 = y_i32 + head + 4;
            for (idx, item) in items.iter().enumerate() {
                let iy_i32 = ly_i32 + (idx as i32) * (CHECK_ITEM_H as i32);
                if iy_i32 + CHECK_ITEM_H as i32 <= vtop as i32
                    || iy_i32 >= vbot as i32
                    || iy_i32 < 0
                {
                    continue;
                }
                let iy = iy_i32 as u32;
                p.rect(x, iy, w, CHECK_ITEM_H, pal.surface);
                let box_x = x + 14;
                let box_y = iy + (CHECK_ITEM_H.saturating_sub(16)) / 2;
                draw_checkbox(p, box_x, box_y, item.checked);
                p.text_sized(
                    box_x + 24,
                    iy + 9,
                    &fit_text_px(&item.label, w.saturating_sub(80), BODY_PX, false),
                    BODY_PX,
                    false,
                    pal.ink,
                );
                if let Some(hb) =
                    clip_hit([x + 4, iy, w.saturating_sub(8), CHECK_ITEM_H], vtop, vbot)
                {
                    state.hit_targets.push((
                        hb,
                        Target::ChecklistToggle {
                            list_id: id.clone(),
                            item_id: item.id.clone(),
                        },
                    ));
                }
            }
        }
        _ => {}
    }
}

fn wrap_lines(text: &str, max_w: u32, size_px: f32, max_lines: usize) -> Vec<String> {
    if max_lines == 0 || max_w == 0 {
        return Vec::new();
    }
    let mut lines = Vec::with_capacity(max_lines);
    let mut current = String::new();
    for word in text.split_whitespace() {
        let prev_len = current.len();
        if prev_len > 0 {
            current.push(' ');
        }
        current.push_str(word);
        if prev_len > 0 && measure_text(&current, size_px, false) > max_w {
            current.truncate(prev_len);
            lines.push(std::mem::take(&mut current));
            if lines.len() + 1 == max_lines {
                current.push_str(word);
                break;
            }
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        if lines.len() + 1 == max_lines {
            let consumed: usize = lines.iter().map(|l| l.split_whitespace().count()).sum();
            let rest = text
                .split_whitespace()
                .skip(consumed)
                .collect::<Vec<_>>()
                .join(" ");
            lines.push(fit_text_px(&rest, max_w, size_px, false).into_owned());
        } else {
            lines.push(fit_text_px(&current, max_w, size_px, false).into_owned());
        }
    }
    lines
}

fn paint_drop_overlay(p: &mut Canvas, x: u32, y: u32, w: u32, h: u32) {
    let pal = p.palette();
    let (bg, border, _, _, detail_fg, fg) = BadgeTone::Accent.colors(pal.dark);
    p.card([x, y, w, h], 10, pal.focus, bg);
    // Dashed inset frame across the whole plugin viewport.
    let mut dx = x + 14;
    while dx + 8 < x + w - 14 {
        p.rect(dx, y + 6, 7, 1, border);
        p.rect(dx, y + h - 7, 7, 1, border);
        dx += 13;
    }
    let mut dy = y + 14;
    while dy + 8 < y + h - 14 {
        p.rect(x + 6, dy, 1, 7, border);
        p.rect(x + w - 7, dy, 1, 7, border);
        dy += 13;
    }
    let cy = y + h / 2;
    draw_drop_icon(p, x + w / 2, cy.saturating_sub(32), fg);
    let title = "Drop files or folders anywhere to send";
    let title_fit = fit_text_px(title, w.saturating_sub(48), BODY_PX, true);
    let tw = measure_text(&title_fit, BODY_PX, true);
    p.text_bold(
        x + w.saturating_sub(tw) / 2,
        cy.saturating_sub(4),
        &title_fit,
        BODY_PX,
        fg,
    );
    let hint = "Release anywhere in this window to add items";
    let hint_fit = fit_text_px(hint, w.saturating_sub(48), SMALL_PX, false);
    let hw = measure_text(&hint_fit, SMALL_PX, false);
    p.text_sized(
        x + w.saturating_sub(hw) / 2,
        cy + 18,
        &hint_fit,
        SMALL_PX,
        false,
        detail_fg,
    );
}

fn paint_context_menu_overlay(
    p: &mut Canvas,
    state: &mut PluginPageState,
    menu: &OpenContextMenu,
    viewport_top: u32,
    viewport_bottom: u32,
) -> [u32; 4] {
    const OPT_H: u32 = 30;
    const PAD: u32 = 4;
    let pal = p.palette();
    let max_label_w = menu
        .actions
        .iter()
        .map(|a| measure_text(&a.label, BODY_PX, false) + if a.icon.is_some() { 26 } else { 0 })
        .max()
        .unwrap_or(96);
    let pop_w = (max_label_w + 28).clamp(144, 240);
    let pop_h = (menu.actions.len() as u32) * OPT_H + PAD * 2;
    let pop_x = menu.x.min(RIGHT.saturating_sub(pop_w));
    let pop_y = if menu.y + pop_h <= viewport_bottom + 36 {
        menu.y.max(viewport_top)
    } else {
        menu.y.saturating_sub(pop_h).max(viewport_top)
    };
    let bounds = [pop_x, pop_y, pop_w, pop_h];

    p.rounded_rect(pop_x + 1, pop_y + 3, pop_w, pop_h, 8, pal.border);
    p.card(bounds, 8, pal.border_strong, pal.surface);

    let (_, _, err_dot, _, _, err_fg) = BadgeTone::Error.colors(pal.dark);

    for (idx, btn) in menu.actions.iter().enumerate() {
        let oy = pop_y + PAD + idx as u32 * OPT_H;
        let row_bounds = [pop_x + 4, oy, pop_w.saturating_sub(8), OPT_H];
        let target = button_target(btn);
        let is_hovered = !btn.disabled && state.hovered.as_ref() == Some(&target);
        let is_pressed = !btn.disabled && state.pressed.as_ref() == Some(&target);
        if is_pressed {
            p.rounded_rect(
                row_bounds[0],
                row_bounds[1] + 1,
                row_bounds[2],
                row_bounds[3] - 2,
                5,
                pal.secondary_hover,
            );
        } else if is_hovered {
            p.rounded_rect(
                row_bounds[0],
                row_bounds[1] + 1,
                row_bounds[2],
                row_bounds[3] - 2,
                5,
                pal.surface_hover,
            );
        }

        let is_danger = matches!(btn.kind, UiButtonKind::Danger);
        let text_col = if btn.disabled {
            pal.muted
        } else if is_danger {
            err_fg
        } else {
            pal.ink
        };
        let icon_col = if btn.disabled {
            pal.border_strong
        } else if is_danger {
            err_dot
        } else if is_hovered {
            pal.ink
        } else {
            pal.muted
        };

        let mut tx = pop_x + 12;
        if let Some(icon) = btn.icon {
            draw_ui_icon(p, icon, pop_x + 18, oy + OPT_H / 2, icon_col);
            tx = pop_x + 32;
        }
        p.text_sized(
            tx,
            oy + 7,
            &fit_text_px(&btn.label, pop_x + pop_w - tx - 10, BODY_PX, false),
            BODY_PX,
            false,
            text_col,
        );
        if !btn.disabled {
            state.hit_targets.push((row_bounds, target));
        }
    }
    bounds
}

fn paint_select_overlay(
    p: &mut Canvas,
    state: &mut PluginPageState,
    open: &OpenSelect,
    options: &[UiSelectOption],
    selected: &str,
    viewport_top: u32,
    viewport_bottom: u32,
) {
    const OPT_H: u32 = 30;
    const PAD: u32 = 4;
    let pal = p.palette();
    let [ax, ay, aw, ah] = open.anchor;
    let max_fit = ((viewport_bottom
        .saturating_sub(viewport_top)
        .saturating_sub(PAD * 2 + 12))
        / OPT_H)
        .max(1) as usize;
    let visible = options.len().min(max_fit.min(10));
    let max_scroll = options.len().saturating_sub(visible);
    let scroll = open.scroll.min(max_scroll);
    if let Some(sel) = state.open_select.as_mut() {
        sel.scroll = scroll;
        sel.max_scroll = max_scroll;
    }
    let pop_h = visible as u32 * OPT_H + PAD * 2;
    let pop_w = aw.max(140);
    let pop_x = ax.min(RIGHT.saturating_sub(pop_w));
    let below_y = ay + ah + 4;
    let pop_y = if below_y + pop_h <= viewport_bottom + 44 {
        below_y
    } else if ay >= pop_h + 4 {
        ay - pop_h - 4
    } else {
        below_y.min(viewport_bottom.saturating_sub(pop_h))
    };

    // Subtle elevation frame + crisp border.
    p.rounded_rect(pop_x + 1, pop_y + 3, pop_w, pop_h, 8, pal.border);
    p.card(
        [pop_x, pop_y, pop_w, pop_h],
        8,
        pal.border_strong,
        pal.surface,
    );

    let scrollbar_w = if max_scroll > 0 { 10 } else { 0 };
    for (idx, opt) in options.iter().skip(scroll).take(visible).enumerate() {
        let oy = pop_y + PAD + idx as u32 * OPT_H;
        let row_bounds = [pop_x + 4, oy, pop_w.saturating_sub(8 + scrollbar_w), OPT_H];
        let target = Target::SelectOption {
            id: open.id.clone(),
            value: opt.id.clone(),
        };
        let is_selected = opt.id == selected;
        let is_hovered = state.hovered.as_ref() == Some(&target);
        if is_selected {
            p.rounded_rect(
                row_bounds[0],
                row_bounds[1] + 1,
                row_bounds[2],
                row_bounds[3] - 2,
                5,
                pal.accent_bg,
            );
        } else if is_hovered {
            p.rounded_rect(
                row_bounds[0],
                row_bounds[1] + 1,
                row_bounds[2],
                row_bounds[3] - 2,
                5,
                pal.surface_hover,
            );
        }
        let text_x = pop_x + 12;
        let max_w = pop_w.saturating_sub(if is_selected { 36 } else { 24 } + scrollbar_w);
        p.text_sized(
            text_x,
            oy + 7,
            &fit_text_px(&opt.label, max_w, BODY_PX, is_selected),
            BODY_PX,
            is_selected,
            if is_selected { pal.focus } else { pal.ink },
        );
        if is_selected {
            p.circle(
                (pop_x + pop_w - 14 - scrollbar_w) as f32,
                (oy + OPT_H / 2) as f32,
                3.0,
                pal.focus,
            );
        }
        state.hit_targets.push((row_bounds, target));
    }
    if max_scroll > 0 {
        let track_x = pop_x + pop_w - 8;
        let track_y = pop_y + PAD + 2;
        let track_h = pop_h.saturating_sub(PAD * 2 + 4);
        let thumb_h = ((track_h as usize * visible) / options.len().max(1))
            .max(18)
            .min(track_h as usize) as u32;
        let travel = track_h.saturating_sub(thumb_h);
        let thumb_y = track_y + ((travel as usize * scroll) / max_scroll.max(1)) as u32;
        p.rounded_rect(track_x, track_y, 4, track_h, 2, pal.border);
        p.rounded_rect(track_x, thumb_y, 4, thumb_h, 2, pal.muted);
    }
}

fn draw_select_chevron(p: &mut Canvas, cx: u32, cy: u32, open: bool, color: u32) {
    let cx = cx as f32;
    let cy = cy as f32;
    for step in 0..=8 {
        let t = step as f32 * 0.5;
        if open {
            p.circle(cx - 4.0 + t, cy + 2.0 - t, 0.95, color);
            p.circle(cx + 4.0 - t, cy + 2.0 - t, 0.95, color);
        } else {
            p.circle(cx - 4.0 + t, cy - 2.0 + t, 0.95, color);
            p.circle(cx + 4.0 - t, cy - 2.0 + t, 0.95, color);
        }
    }
}

fn paint_icon_button(
    p: &mut Canvas,
    bounds: [u32; 4],
    icon: UiIcon,
    kind: UiButtonKind,
    ctrl: ControlState,
) {
    let pal = p.palette();
    let (bg, border, fg) = if ctrl.disabled {
        (pal.surface, pal.border, pal.border_strong)
    } else if matches!(kind, UiButtonKind::Danger) {
        let (_, err_bdr, err_dot, _, _, err_fg) = BadgeTone::Error.colors(pal.dark);
        if ctrl.pressed || ctrl.hovered {
            (pal.surface_hover, err_bdr, err_fg)
        } else {
            (pal.surface, pal.border, err_dot)
        }
    } else if matches!(kind, UiButtonKind::Primary) {
        (pal.focus, pal.focus, pal.on_primary)
    } else if ctrl.pressed {
        (pal.secondary_pressed, pal.border_strong, pal.ink)
    } else if ctrl.hovered {
        (pal.secondary_hover, pal.border_strong, pal.ink)
    } else {
        (pal.surface, pal.border, pal.muted)
    };
    p.card(bounds, 6, border, bg);
    let cx = bounds[0] + bounds[2] / 2;
    let cy = bounds[1] + bounds[3] / 2;
    draw_ui_icon(p, icon, cx, cy, fg);
}

fn draw_ui_icon(p: &mut Canvas, icon: UiIcon, cx: u32, cy: u32, color: u32) {
    let cxf = cx as f32;
    let cyf = cy as f32;
    match icon {
        UiIcon::ArrowUp => {
            p.rect(cx.saturating_sub(1), cy.saturating_sub(3), 2, 8, color);
            for step in 0..=6 {
                let t = step as f32 * 0.5;
                p.circle(cxf - t, cyf - 3.5 + t, 0.9, color);
                p.circle(cxf + t, cyf - 3.5 + t, 0.9, color);
            }
        }
        UiIcon::ArrowDown => {
            p.rect(cx.saturating_sub(1), cy.saturating_sub(4), 2, 8, color);
            for step in 0..=6 {
                let t = step as f32 * 0.5;
                p.circle(cxf - t, cyf + 3.5 - t, 0.9, color);
                p.circle(cxf + t, cyf + 3.5 - t, 0.9, color);
            }
        }
        UiIcon::Copy => {
            // Back rectangle (top-right)
            p.rect(cx.saturating_sub(2), cy.saturating_sub(5), 7, 1, color);
            p.rect(cx + 4, cy.saturating_sub(5), 1, 7, color);
            // Front rectangle (bottom-left)
            let x0 = cx.saturating_sub(5);
            let y0 = cy.saturating_sub(2);
            p.rect(x0, y0, 7, 1, color);
            p.rect(x0, y0 + 6, 7, 1, color);
            p.rect(x0, y0, 1, 7, color);
            p.rect(x0 + 6, y0, 1, 7, color);
        }
        UiIcon::Edit => {
            // Clean 45-degree pencil stroke + nib
            for step in 0..=10 {
                let t = step as f32 * 0.7;
                p.circle(cxf - 3.5 + t, cyf + 3.5 - t, 1.05, color);
            }
            p.rect(cx.saturating_sub(5), cy + 3, 3, 2, color);
        }
        UiIcon::Trash => {
            // Handle + lid
            p.rect(cx.saturating_sub(2), cy.saturating_sub(5), 4, 1, color);
            p.rect(cx.saturating_sub(5), cy.saturating_sub(3), 10, 1, color);
            // Bin walls + bottom
            p.rect(cx.saturating_sub(4), cy.saturating_sub(2), 1, 7, color);
            p.rect(cx + 3, cy.saturating_sub(2), 1, 7, color);
            p.rect(cx.saturating_sub(4), cy + 4, 8, 1, color);
            // Inner ribs
            p.rect(cx.saturating_sub(1), cy.saturating_sub(1), 1, 4, color);
            p.rect(cx + 1, cy.saturating_sub(1), 1, 4, color);
        }
        UiIcon::Play => {
            for col in 0..7u32 {
                let half = (6 - col) / 2;
                p.rect(
                    cx.saturating_sub(3) + col,
                    cy.saturating_sub(half),
                    1,
                    half * 2 + 1,
                    color,
                );
            }
        }
        UiIcon::Plus => {
            p.rect(cx.saturating_sub(4), cy.saturating_sub(1), 9, 2, color);
            p.rect(cx.saturating_sub(1), cy.saturating_sub(4), 2, 9, color);
        }
    }
}

fn draw_chevron(p: &mut Canvas, cx: u32, cy: u32, expanded: bool, color: u32) {
    let cx = cx as f32;
    let cy = cy as f32;
    for step in 0..=8 {
        let t = step as f32 * 0.5;
        if expanded {
            p.circle(cx - 4.0 + t, cy - 2.0 + t, 0.95, color);
            p.circle(cx + 4.0 - t, cy - 2.0 + t, 0.95, color);
        } else {
            p.circle(cx - 2.0 + t, cy - 4.0 + t, 0.95, color);
            p.circle(cx - 2.0 + t, cy + 4.0 - t, 0.95, color);
        }
    }
}

fn draw_drop_icon(p: &mut Canvas, cx: u32, top_y: u32, color: u32) {
    // Minimal 16x14 vector upload-into-tray icon.
    p.rect(cx.saturating_sub(1), top_y, 2, 10, color);
    p.rect(cx.saturating_sub(3), top_y + 2, 2, 2, color);
    p.rect(cx + 1, top_y + 2, 2, 2, color);
    p.rect(cx.saturating_sub(5), top_y + 4, 2, 2, color);
    p.rect(cx + 3, top_y + 4, 2, 2, color);
    p.rect(cx.saturating_sub(8), top_y + 10, 2, 5, color);
    p.rect(cx + 6, top_y + 10, 2, 5, color);
    p.rect(cx.saturating_sub(8), top_y + 13, 16, 2, color);
}

fn draw_star(p: &mut Canvas, cx: u32, cy: u32, color: u32) {
    // Crisp 5-point star built from overlapping anti-aliased dots along each ray.
    let cx = cx as f32;
    let cy = cy as f32;
    p.circle(cx, cy, 2.3, color);
    for i in 0..5 {
        let angle = -std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::TAU / 5.0;
        let (sin_a, cos_a) = angle.sin_cos();
        p.circle(cx + cos_a * 2.5, cy + sin_a * 2.5, 1.45, color);
        p.circle(cx + cos_a * 4.4, cy + sin_a * 4.4, 0.95, color);
    }
}

fn draw_checkbox(p: &mut Canvas, x: u32, y: u32, checked: bool) {
    let pal = p.palette();
    if checked {
        p.rounded_rect(x, y, 16, 16, 4, pal.focus);
        // Simple crisp checkmark pixels inside 16x16 square.
        p.rect(x + 4, y + 8, 2, 3, pal.on_primary);
        p.rect(x + 6, y + 10, 2, 2, pal.on_primary);
        p.rect(x + 8, y + 8, 2, 2, pal.on_primary);
        p.rect(x + 10, y + 6, 2, 2, pal.on_primary);
        p.rect(x + 11, y + 4, 2, 2, pal.on_primary);
    } else {
        p.card([x, y, 16, 16], 4, pal.border_strong, pal.surface);
    }
}

fn control_state(state: &PluginPageState, target: &Target, disabled: bool) -> ControlState {
    ControlState {
        hovered: !disabled && state.hovered.as_ref() == Some(target),
        pressed: !disabled && state.pressed.as_ref() == Some(target),
        focused: false,
        disabled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::dialog_canvas::Canvas;

    fn sample_snapshot(doc: UiDocument) -> PluginSnapshot {
        PluginSnapshot {
            id: PluginId::parse("hexaflow").unwrap(),
            name: "HexaFlow".into(),
            version: "0.1.0".into(),
            description: "Rules".into(),
            enabled: true,
            ha_blocked: false,
            ha_plugin_switch: true,
            state: PluginState::Running,
            badge: "Running".into(),
            tone: Tone::Ok,
            detail: String::new(),
            capabilities: vec!["ui".into(), "tray".into()],
            ui: Some(std::sync::Arc::new(doc)),
            tray_item: None,
            tray_items: Vec::new(),
            tray_icon_state: None,
            tray_drop_enabled: false,
        }
    }

    #[test]
    fn select_overlay_opens_picks_option_and_dismisses_on_escape() {
        let doc = UiDocument {
            hide_host_header: false,
            sticky_top: Vec::new(),
            nodes: vec![UiNode::Select {
                id: "mode".into(),
                label: "Match mode".into(),
                options: vec![
                    UiSelectOption {
                        id: "all".into(),
                        label: "All conditions".into(),
                    },
                    UiSelectOption {
                        id: "any".into(),
                        label: "Any condition".into(),
                    },
                ],
                selected: "all".into(),
            }],
        };
        let snap = sample_snapshot(doc);
        let mut state = PluginPageState::default();
        let mut canvas = Canvas::new(920, 640, 0xffffff);

        paint_plugin_viewport(&mut canvas, &mut state, &snap, 80, 560);
        let toggle = state
            .hit_targets
            .iter()
            .find(|(_, t)| matches!(t, Target::SelectToggle { id, .. } if id == "mode"))
            .expect("select toggle hit target")
            .clone();

        // Click opens overlay without emitting network action.
        assert!(state.activate(toggle.1.clone(), 100.0, &snap).is_none());
        assert!(state.open_select.is_some());

        // Repaint renders overlay options on top.
        paint_plugin_viewport(&mut canvas, &mut state, &snap, 80, 560);
        let opt = state
            .hit_targets
            .iter()
            .find(|(_, t)| {
                matches!(t, Target::SelectOption { id, value } if id == "mode" && value == "any")
            })
            .expect("select option hit target")
            .clone();

        // Activating option emits HostMessage::Select and closes overlay.
        let action = state.activate(opt.1, 100.0, &snap);
        assert!(matches!(
            action,
            Some(PluginUiAction::Send(_, HostMessage::Select { ref id, ref value }))
                if id == "mode" && value == "any"
        ));
        assert!(state.open_select.is_none());

        // Re-open and dismiss with Escape.
        state.activate(toggle.1, 100.0, &snap);
        assert!(state.open_select.is_some());
        assert!(!state.dismiss_select_for_key(KeyCode::Enter));
        assert!(state.open_select.is_some());
        assert!(state.dismiss_select_for_key(KeyCode::Escape));
        assert!(state.open_select.is_none());
    }

    #[test]
    fn context_menu_and_clickable_badge_emit_actions() {
        let doc = UiDocument {
            hide_host_header: false,
            sticky_top: Vec::new(),
            nodes: vec![UiNode::List {
                id: "rules".into(),
                title: "Rules".into(),
                header_action: None,
                selectable: false,
                selected: None,
                empty_text: String::new(),
                empty_detail: String::new(),
                compact: false,
                items: vec![UiListItem {
                    id: "r1".into(),
                    title: "Videos & Media".into(),
                    subtitle: "2 conditions".into(),
                    badge: Some("Active".into()),
                    badge_tone: Some(Tone::Ok),
                    badge_action_id: Some("rule_toggle:r1".into()),
                    favorite: false,
                    action_id: None,
                    action_label: None,
                    actions: Vec::new(),
                    context_actions: vec![
                        UiButton {
                            id: "rule_dup:r1".into(),
                            label: "Duplicate".into(),
                            kind: UiButtonKind::Secondary,
                            disabled: false,
                            picker: None,
                            icon: Some(UiIcon::Copy),
                        },
                        UiButton {
                            id: "rule_del:r1".into(),
                            label: "Delete".into(),
                            kind: UiButtonKind::Danger,
                            disabled: false,
                            picker: None,
                            icon: Some(UiIcon::Trash),
                        },
                    ],
                }],
                footer_left: Vec::new(),
                footer_right: Vec::new(),
            }],
        };
        let snap = sample_snapshot(doc);
        let mut state = PluginPageState::default();
        let mut canvas = Canvas::new(920, 640, 0xffffff);
        paint_plugin_viewport(&mut canvas, &mut state, &snap, 80, 560);

        // Badge click triggers rule_toggle:r1
        let badge = state
            .hit_targets
            .iter()
            .find(|(_, t)| matches!(t, Target::Action(id) if id == "rule_toggle:r1"))
            .expect("clickable badge target")
            .clone();
        let toggle_act = state.activate(badge.1, 100.0, &snap);
        assert!(matches!(
            toggle_act,
            Some(PluginUiAction::Send(_, HostMessage::Action { ref id })) if id == "rule_toggle:r1"
        ));

        // Right-click on row opens context menu with Duplicate & Delete
        let row_bounds = state.context_targets[0].0;
        assert!(state.open_context_at((row_bounds[0] + 10) as f64, (row_bounds[1] + 10) as f64));
        assert!(state.open_context_menu.is_some());

        // Trackpad micro-scroll / zero-scroll jitter must NOT dismiss context menu.
        assert!(!state.on_wheel(MouseScrollDelta::PixelDelta(
            tao::dpi::PhysicalPosition::new(0.0, 2.0)
        )));
        assert!(state.open_context_menu.is_some());

        paint_plugin_viewport(&mut canvas, &mut state, &snap, 80, 560);
        assert!(state.context_menu_bounds.is_some());
        let del = state
            .hit_targets
            .iter()
            .find(|(_, t)| matches!(t, Target::Action(id) if id == "rule_del:r1"))
            .expect("context delete target")
            .clone();
        let del_act = state.activate(del.1, 100.0, &snap);
        assert!(matches!(
            del_act,
            Some(PluginUiAction::Send(_, HostMessage::Action { ref id })) if id == "rule_del:r1"
        ));
        assert!(state.open_context_menu.is_none());
    }

    #[test]
    fn sticky_top_remains_pinned_when_body_scrolls() {
        let body: Vec<UiNode> = (0..12)
            .map(|i| UiNode::TextInput {
                id: format!("f{i}"),
                label: format!("Field {i}"),
                value: String::new(),
                placeholder: String::new(),
                masked: false,
                submit_label: None,
            })
            .collect();
        let doc = UiDocument {
            hide_host_header: false,
            sticky_top: vec![UiNode::ButtonRow {
                buttons: vec![UiButton {
                    id: "rule_back".into(),
                    label: "<- Back to Rules".into(),
                    kind: UiButtonKind::Secondary,
                    disabled: false,
                    picker: None,
                    icon: None,
                }],
            }],
            nodes: body,
        };
        let snap = sample_snapshot(doc);
        let mut state = PluginPageState::default();
        let mut canvas = Canvas::new(920, 480, 0xffffff);

        paint_plugin_viewport(&mut canvas, &mut state, &snap, 80, 380);
        let back_y0 = state
            .hit_targets
            .iter()
            .find(|(_, t)| matches!(t, Target::Action(id) if id == "rule_back"))
            .expect("sticky back button")
            .0[1];

        state.scroll = 200;
        paint_plugin_viewport(&mut canvas, &mut state, &snap, 80, 380);
        let back_y1 = state
            .hit_targets
            .iter()
            .find(|(_, t)| matches!(t, Target::Action(id) if id == "rule_back"))
            .expect("sticky back button after scroll")
            .0[1];
        assert_eq!(back_y0, back_y1);
    }
}
