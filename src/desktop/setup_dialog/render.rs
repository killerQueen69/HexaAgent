//! Canvas rendering for the setup and settings dialog.
use super::super::dialog_canvas::{
    BODY_PX, Canvas, ControlState, SMALL_PX, button_width, fit_text_px, measure_text,
};
use super::layout::{Button, ButtonStyle, sidebar_layout};
use super::plugin_page::{PluginPageState, paint_plugin_viewport, tone_to_badge};
use super::rows::tray_location;
use super::{
    Action, COMMANDS_PER_PAGE, CONTENT_LEFT, FOOTER_HEIGHT, PLUGIN_VIEWPORT_BOTTOM_PAD,
    PLUGIN_VIEWPORT_TOP, Page, ROW_TOP_SETTINGS, SHORTCUTS_PER_PAGE, SIDEBAR_PAD, SIDEBAR_W,
    STATUS_BAR_HEIGHT, STATUS_BAR_TOP, TRAY_TAB_LABEL, View, W, WELCOME_HELP_GAP,
    WELCOME_HELP_LINE_HEIGHT,
};
use std::borrow::Cow;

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
    let content_left = page.content_left();
    let content_right = page.content_right();
    let content_w = content_right - content_left;
    let (heading, subtitle): (Cow<'_, str>, &str) = match page {
        Page::Welcome => (
            Cow::Borrowed("Welcome to HexaAgent"),
            "Choose how you want to use HexaAgent. You can change this anytime.",
        ),
        Page::SetupConnections => (
            Cow::Borrowed("Connections"),
            "Connect Home Assistant and MQTT, or continue to use HexaAgent locally.",
        ),
        Page::SetupExposure { custom: false } => (
            Cow::Borrowed("Home Assistant entities"),
            "Pick a preset for Home Assistant, or customize individual entities.",
        ),
        Page::SetupExposure { custom: true } => (
            Cow::Borrowed("Customize entities"),
            "Choose which entity groups appear in Home Assistant.",
        ),
        Page::SetupPlugins => (
            Cow::Borrowed("Plugins"),
            if view.host_features {
                "Install optional plugins, or continue to finish setup."
            } else {
                "Install the plugin you need, or add one from your plugins folder."
            },
        ),
        Page::Finish => (
            Cow::Borrowed("Permissions & finish"),
            if view.host_features {
                "Review system access. HexaAgent lives in the menu bar or system tray."
            } else {
                "Review startup and notifications. HexaAgent lives in the menu bar or system tray."
            },
        ),
        Page::Network => (Cow::Borrowed("Connections"), ""),
        Page::Exposure { .. } => (Cow::Borrowed("HA Entities"), ""),
        Page::Commands => (Cow::Borrowed("Commands"), ""),
        Page::Shortcuts => (Cow::Borrowed("Shortcuts"), ""),
        Page::Tray => (Cow::Borrowed(TRAY_TAB_LABEL), ""),
        Page::Settings => (Cow::Borrowed("Settings"), ""),
        Page::Permissions => (Cow::Borrowed("Permissions"), ""),
        Page::Notifications => (Cow::Borrowed("Notifications"), ""),
        Page::Plugins => (Cow::Borrowed("Plugins"), ""),
        Page::Plugin(idx) => (
            Cow::Borrowed(
                view.plugins
                    .get(idx)
                    .map_or("Plugin", |plugin| plugin.name.as_str()),
            ),
            "",
        ),
    };
    if let Some((step, total)) = page.onboarding_step(view.host_features) {
        p.step_progress(content_left, 16, content_w, step, total);
        p.text(content_left, 40, &heading, 2, pal.ink);
        if !subtitle.is_empty() {
            p.text_sized(content_left, 72, subtitle, BODY_PX, false, pal.muted);
        }
    } else {
        // Left navigation sidebar.
        p.rect(0, 0, SIDEBAR_W, height, pal.surface);
        p.rect(SIDEBAR_W, 0, 1, height, pal.border);
        p.text_bold(SIDEBAR_PAD + 10, 18, "HexaAgent", 15.0, pal.ink);
        let (groups, _, _) = sidebar_layout(view);
        for group in groups {
            p.text_sized(
                SIDEBAR_PAD + 10,
                group.y + 3,
                group.heading,
                10.5,
                true,
                pal.muted,
            );
        }

        let max_heading_w = content_w.saturating_sub(140);
        let fitted_heading = fit_text_px(&heading, max_heading_w, 18.0, true);
        p.text(content_left, 16, &fitted_heading, 2, pal.ink);
        p.card(
            [content_left, STATUS_BAR_TOP, content_w, STATUS_BAR_HEIGHT],
            8,
            pal.border,
            pal.surface,
        );
        let mut badge_x = content_left + 10;
        let badge_y = STATUS_BAR_TOP + (STATUS_BAR_HEIGHT - 28) / 2;
        for (key, value, tone) in view.status_badges() {
            let w_badge = p.status_badge(badge_x, badge_y, key, &value, tone);
            badge_x += w_badge + 8;
        }
        if let Some((label, _)) = view.header_action() {
            let action_x = content_right - 12 - button_width(label, 24);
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
        if let Some(crumb) = page.subpage_breadcrumb() {
            p.text_sized(
                content_left,
                ROW_TOP_SETTINGS + 2,
                crumb,
                SMALL_PX,
                true,
                pal.muted,
            );
        }
    }
    if page == Page::Welcome {
        let [location, help] = tray_location();
        let y = view.rows_end(page) + WELCOME_HELP_GAP;
        p.text_sized(content_left + 14, y, location, SMALL_PX, false, pal.muted);
        p.text_sized(
            content_left + 14,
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
            let title_x = CONTENT_LEFT + back_w + 14;
            let restart_reserve = if plugin.enabled {
                button_width("Restart", 20) + 12
            } else {
                0
            };
            let chip_w = Canvas::status_chip_width(&plugin.badge);
            let chip_x = content_right.saturating_sub(restart_reserve + chip_w);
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
    let total_rows_h: u32 = rows
        .iter()
        .enumerate()
        .map(|(i, row)| row.height(page, i))
        .sum();
    if total_rows_h > 0 {
        p.card(
            [content_left, row_start, content_w, total_rows_h],
            8,
            pal.border,
            pal.surface,
        );
    }
    if page == Page::Shortcuts && view.ha_bindings.len() > SHORTCUTS_PER_PAGE {
        let page_num = view.shortcuts_offset / SHORTCUTS_PER_PAGE + 1;
        let total_pages = view.ha_bindings.len().div_ceil(SHORTCUTS_PER_PAGE);
        let label = format!("Page {page_num} of {total_pages}");
        let label_w = measure_text(&label, SMALL_PX, false);
        p.text_sized(
            content_right - 2 - label_w,
            row_start + total_rows_h + 8,
            &label,
            SMALL_PX,
            false,
            pal.muted,
        );
    }
    if page == Page::Commands && view.commands.len() > COMMANDS_PER_PAGE {
        let page_num = view.commands_offset / COMMANDS_PER_PAGE + 1;
        let total_pages = view.commands.len().div_ceil(COMMANDS_PER_PAGE);
        let label = format!("Page {page_num} of {total_pages}");
        let label_w = measure_text(&label, SMALL_PX, false);
        p.text_sized(
            content_right - 2 - label_w,
            row_start + total_rows_h + 8,
            &label,
            SMALL_PX,
            false,
            pal.muted,
        );
    }
    let mut y = row_start;
    for (index, row) in rows.into_iter().enumerate() {
        let row_height = row.height(page, index);
        let next_row = y + row_height;
        if index > 0 {
            p.rect(content_left + 14, y, content_w - 28, 1, pal.border);
        }
        let mut text_edge = buttons
            .iter()
            .filter(|button| {
                !matches!(button.style, ButtonStyle::SidebarItem(_))
                    && (y..next_row).contains(&button.bounds[1])
            })
            .map(Button::visual_left)
            .min()
            .unwrap_or(content_right - 10);
        if let Some((ref chip_label, chip_tone)) = row.status {
            let chip_w = Canvas::status_chip_width(chip_label);
            let chip_x = text_edge.saturating_sub(chip_w + 10);
            let chip_y = y + (row_height.saturating_sub(28)) / 2;
            p.status_chip(chip_x, chip_y, chip_label, chip_tone);
            text_edge = chip_x;
        }
        let max_text_w = text_edge.saturating_sub(content_left + 28);
        let title_y = y + if row.detail[1].is_empty() {
            (row_height - 39) / 2
        } else {
            9
        };
        let title = fit_text_px(&row.title, max_text_w, BODY_PX, true);
        p.text_bold(content_left + 16, title_y, &title, BODY_PX, pal.ink);
        for (line, detail) in row.detail.into_iter().enumerate() {
            if detail.is_empty() {
                continue;
            }
            let detail = fit_text_px(&detail, max_text_w, SMALL_PX, false);
            p.text_sized(
                content_left + 16,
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
    let feedback = fit_text_px(feedback, content_w, SMALL_PX, false);
    let footer = height - FOOTER_HEIGHT;
    if !feedback.is_empty() {
        p.text_sized(
            content_left,
            footer - 20,
            &feedback,
            SMALL_PX,
            false,
            if view.failed { pal.error } else { pal.muted },
        );
    }
    p.footer_divider(content_left, content_right, footer);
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
            ButtonStyle::Tab(active) => p.tab(button.bounds, &button.label, active, state),
            ButtonStyle::SidebarItem(active) => {
                p.sidebar_item(button.bounds, &button.label, active, state)
            }
            ButtonStyle::Segment(active) => p.segment(button.bounds, &button.label, active, state),
            ButtonStyle::Toggle(on) => p.toggle_switch(button.bounds, on, state),
            ButtonStyle::Button(kind) => p.button_styled(button.bounds, &button.label, kind, state),
        }
    }
}
