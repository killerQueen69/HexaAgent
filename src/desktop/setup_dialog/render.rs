//! Canvas rendering for the setup and settings dialog.
use super::super::dialog_canvas::{
    BODY_PX, Canvas, ControlState, SMALL_PX, button_width, fit_text_px, measure_text,
};
use super::layout::{Button, ButtonStyle};
use super::plugin_page::{PluginPageState, paint_plugin_viewport, tone_to_badge};
use super::rows::tray_location;
use super::{
    Action, COMMANDS_PER_PAGE, FOOTER_HEIGHT, LEFT, PLUGIN_VIEWPORT_BOTTOM_PAD,
    PLUGIN_VIEWPORT_TOP, Page, RIGHT, ROW_TOP_SETTINGS, SHORTCUTS_LIST_GAP, SHORTCUTS_PER_PAGE,
    STATUS_BAR_HEIGHT, STATUS_BAR_TOP, TAB_HEIGHT, TABS_TOP, View, W, WELCOME_HELP_GAP,
    WELCOME_HELP_LINE_HEIGHT,
};

pub(super) struct PaintInput<'a> {
    pub(super) view: &'a View,
    pub(super) page: Page,
    pub(super) height: u32,
    pub(super) buttons: &'a [Button],
    pub(super) current_focus: Action,
    pub(super) hovered: Option<Action>,
    pub(super) pressed: Option<Action>,
    pub(super) feedback_text: &'a str,
    pub(super) physical_w: u32,
    pub(super) physical_h: u32,
}

pub(super) fn paint(p: &mut Canvas, input: PaintInput<'_>, plugin_ui: &mut PluginPageState) {
    let PaintInput {
        view,
        page,
        height,
        buttons,
        current_focus,
        hovered,
        pressed,
        feedback_text,
        physical_w,
        physical_h,
    } = input;
    let pal = p.palette();
    p.resize_surface(W, height, physical_w, physical_h);
    p.clear_background();
    let (heading, subtitle) = match page {
        Page::Welcome => (
            "Connections",
            "Connect Home Assistant and MQTT, or continue to use HexaAgent locally.",
        ),
        Page::SetupExposure { custom: false } => (
            "Home Assistant entities",
            "Pick a preset for Home Assistant, or customize individual entities.",
        ),
        Page::SetupExposure { custom: true } => (
            "Customize entities",
            "Choose which entity groups appear in Home Assistant.",
        ),
        Page::SetupPrivacy => (
            "Door privacy",
            "Choose what happens when your Home Assistant door sensor opens.",
        ),
        Page::FocusTargets { .. } => (
            "Desktop switch target",
            "Choose where to switch when the door opens.",
        ),
        Page::Finish => (
            "Permissions & finish",
            "Review system access. HexaAgent lives in the menu bar or system tray.",
        ),
        _ => ("HexaAgent Settings", ""),
    };
    if let Some(step) = page.onboarding_step() {
        p.step_progress(LEFT, 16, RIGHT - LEFT, step, 4);
        p.text(LEFT, 38, heading, 2, pal.ink);
        if !subtitle.is_empty() {
            p.text_sized(LEFT, 70, subtitle, BODY_PX, false, pal.muted);
        }
    } else {
        p.text(LEFT, 16, heading, 2, pal.ink);
        if !subtitle.is_empty() {
            p.text_sized(LEFT, 48, subtitle, BODY_PX, false, pal.muted);
        }
    }
    if !page.onboarding() {
        p.card(
            [LEFT, STATUS_BAR_TOP, RIGHT - LEFT, STATUS_BAR_HEIGHT],
            8,
            pal.border,
            pal.surface,
        );
        let mut badge_x = LEFT + 10;
        let badge_y = STATUS_BAR_TOP + (STATUS_BAR_HEIGHT - 28) / 2;
        for (key, value, tone) in view.status_badges() {
            let w_badge = p.status_badge(badge_x, badge_y, key, value, tone);
            badge_x += w_badge + 8;
        }
        if let Some((label, _)) = view.header_action() {
            let action_x = RIGHT - 12 - button_width(label, 24);
            if action_x > badge_x + 12 {
                p.rect(
                    action_x - 12,
                    STATUS_BAR_TOP + 10,
                    1,
                    STATUS_BAR_HEIGHT - 20,
                    pal.border,
                );
            }
        }
        // Subtle baseline rule under the underline tab bar.
        p.rect(LEFT, TABS_TOP + TAB_HEIGHT - 1, RIGHT - LEFT, 1, pal.border);
        if let Some(crumb) = page.subpage_breadcrumb() {
            p.text_sized(LEFT, ROW_TOP_SETTINGS + 2, crumb, SMALL_PX, true, pal.muted);
        }
    }
    if page == Page::Welcome {
        let [location, help] = tray_location();
        let y = view.rows_end(page) + WELCOME_HELP_GAP;
        p.text_sized(LEFT + 14, y, location, SMALL_PX, false, pal.muted);
        p.text_sized(
            LEFT + 14,
            y + WELCOME_HELP_LINE_HEIGHT,
            help,
            SMALL_PX,
            false,
            pal.muted,
        );
    }
    let rows = if matches!(page, Page::Plugin(_)) {
        Vec::new()
    } else {
        view.rows(page)
    };
    if let Page::Plugin(idx) = page
        && let Some(plugin) = view.plugins.get(idx)
    {
        let hide_header = plugin.ui.as_ref().is_some_and(|doc| doc.hide_host_header);
        if !hide_header {
            let back_w = button_width("<- Plugins", 20);
            let title_x = LEFT + back_w + 14;
            let restart_reserve = if plugin.enabled {
                button_width("Restart", 20) + 12
            } else {
                0
            };
            let chip_w = Canvas::status_chip_width(&plugin.badge);
            let chip_x = RIGHT.saturating_sub(restart_reserve + chip_w);
            p.status_chip(
                chip_x,
                ROW_TOP_SETTINGS + 3,
                &plugin.badge,
                tone_to_badge(plugin.tone),
            );
            let max_title_w = chip_x.saturating_sub(title_x + 12);
            p.text_bold(
                title_x,
                ROW_TOP_SETTINGS + 9,
                &fit_text_px(&plugin.name, max_title_w, BODY_PX, true),
                BODY_PX,
                pal.ink,
            );
        }
        let viewport_top = if hide_header {
            ROW_TOP_SETTINGS
        } else {
            PLUGIN_VIEWPORT_TOP
        };
        let viewport_bottom = height - FOOTER_HEIGHT - PLUGIN_VIEWPORT_BOTTOM_PAD;
        paint_plugin_viewport(p, plugin_ui, plugin, viewport_top, viewport_bottom);
    }
    let row_start = page.row_top();
    if page == Page::Shortcuts {
        let pinned_h = rows.first().map_or(0, |r| r.height(page, 0));
        if pinned_h > 0 {
            p.card(
                [LEFT, row_start, RIGHT - LEFT, pinned_h],
                8,
                pal.border,
                pal.surface,
            );
        }
        let section_y = row_start + pinned_h + 11;
        p.text_bold(
            LEFT + 2,
            section_y,
            "Home Assistant shortcuts",
            SMALL_PX,
            pal.muted,
        );
        if view.ha_bindings.len() > SHORTCUTS_PER_PAGE {
            let page_num = view.shortcuts_offset / SHORTCUTS_PER_PAGE + 1;
            let total_pages = view.ha_bindings.len().div_ceil(SHORTCUTS_PER_PAGE);
            let label = format!("Page {page_num} of {total_pages}");
            let label_w = measure_text(&label, SMALL_PX, false);
            p.text_sized(
                RIGHT - 2 - label_w,
                section_y,
                &label,
                SMALL_PX,
                false,
                pal.muted,
            );
        }
        let rest_start = row_start + pinned_h + SHORTCUTS_LIST_GAP;
        let rest_h: u32 = rows
            .iter()
            .enumerate()
            .skip(1)
            .map(|(i, row)| row.height(page, i))
            .sum();
        if rest_h > 0 {
            p.card(
                [LEFT, rest_start, RIGHT - LEFT, rest_h],
                8,
                pal.border,
                pal.surface,
            );
        }
    } else {
        let total_rows_h: u32 = rows
            .iter()
            .enumerate()
            .map(|(i, row)| row.height(page, i))
            .sum();
        if total_rows_h > 0 {
            p.card(
                [LEFT, row_start, RIGHT - LEFT, total_rows_h],
                8,
                pal.border,
                pal.surface,
            );
        }
        if page == Page::Commands && view.commands.len() > COMMANDS_PER_PAGE {
            let page_num = view.commands_offset / COMMANDS_PER_PAGE + 1;
            let total_pages = view.commands.len().div_ceil(COMMANDS_PER_PAGE);
            let label = format!("Page {page_num} of {total_pages}");
            let label_w = measure_text(&label, SMALL_PX, false);
            p.text_sized(
                RIGHT - 2 - label_w,
                row_start + total_rows_h + 8,
                &label,
                SMALL_PX,
                false,
                pal.muted,
            );
        }
    }
    let mut y = row_start;
    for (index, row) in rows.into_iter().enumerate() {
        if page == Page::Shortcuts && index == 1 {
            y += SHORTCUTS_LIST_GAP;
        }
        let row_height = row.height(page, index);
        let next_row = y + row_height;
        if index > 0 && !(page == Page::Shortcuts && index == 1) {
            p.rect(LEFT + 14, y, RIGHT - LEFT - 28, 1, pal.border);
        }
        let mut text_edge = buttons
            .iter()
            .filter(|button| (y..next_row).contains(&button.bounds[1]))
            .map(Button::visual_left)
            .min()
            .unwrap_or(RIGHT - 10);
        if let Some((ref chip_label, chip_tone)) = row.status {
            let chip_w = Canvas::status_chip_width(chip_label);
            let chip_x = text_edge.saturating_sub(chip_w + 10);
            let chip_y = y + (row_height.saturating_sub(28)) / 2;
            p.status_chip(chip_x, chip_y, chip_label, chip_tone);
            text_edge = chip_x;
        }
        let max_text_w = text_edge.saturating_sub(LEFT + 28);
        let title_y = y + if row.detail[1].is_empty() {
            (row_height - 39) / 2
        } else {
            9
        };
        let title = fit_text_px(&row.title, max_text_w, BODY_PX, true);
        p.text_bold(LEFT + 16, title_y, &title, BODY_PX, pal.ink);
        for (line, detail) in row.detail.into_iter().enumerate() {
            if detail.is_empty() {
                continue;
            }
            let detail = fit_text_px(&detail, max_text_w, SMALL_PX, false);
            p.text_sized(
                LEFT + 16,
                title_y + 22 + line as u32 * 18,
                &detail,
                SMALL_PX,
                false,
                if line == 0 {
                    row.detail_tone.color(pal)
                } else {
                    pal.muted
                },
            );
        }
        y = next_row;
    }
    let feedback = if view.failed {
        "Startup failed. Open the log to see what went wrong."
    } else if feedback_text.is_empty() && page == Page::Shortcuts {
        &view.ha_feedback
    } else {
        feedback_text
    };
    let feedback = fit_text_px(feedback, RIGHT - LEFT, SMALL_PX, false);
    let footer = height - FOOTER_HEIGHT;
    if !feedback.is_empty() {
        p.text_sized(
            LEFT,
            footer - 20,
            &feedback,
            SMALL_PX,
            false,
            if view.failed { pal.error } else { pal.muted },
        );
    }
    p.footer_divider(LEFT, RIGHT, footer);
    let focus = if buttons.iter().any(|b| b.action.same_control(current_focus)) {
        current_focus
    } else {
        buttons.last().expect("footer action").action
    };
    for button in buttons {
        let state = ControlState {
            hovered: hovered.is_some_and(|a| a == button.action) && !button.disabled,
            pressed: pressed.is_some_and(|a| a == button.action) && !button.disabled,
            focused: button.action.same_control(focus) && !button.disabled,
            disabled: button.disabled,
        };
        if let Some(lbl) = button.toggle_label {
            let lbl_w = measure_text(lbl, SMALL_PX, false);
            let lbl_x = button.bounds[0].saturating_sub(lbl_w + 8);
            let lbl_y = button.bounds[1] + (button.bounds[3].saturating_sub(16)) / 2;
            p.text_sized(lbl_x, lbl_y, lbl, SMALL_PX, false, pal.muted);
        }
        match button.style {
            ButtonStyle::Tab(active) => p.tab(button.bounds, button.label, active, state),
            ButtonStyle::Segment(active) => p.segment(button.bounds, button.label, active, state),
            ButtonStyle::Toggle(on) => p.toggle_switch(button.bounds, on, state),
            ButtonStyle::Button(kind) => p.button_styled(button.bounds, button.label, kind, state),
        }
    }
}
