//! Control geometry and hit-target layout for setup/settings pages.
use super::super::dialog_canvas::{ButtonKind, SMALL_PX, TOGGLE_W, button_width, measure_text};
use super::{
    Action, BUTTON_HEIGHT, COMMANDS_PER_PAGE, CONTENT_LEFT, FOOTER_HEIGHT, MAX_SIDEBAR_PLUGINS,
    NotificationState, OptionButton, Page, RIGHT, ROW_TOP_SETTINGS, SHORTCUTS_PER_PAGE,
    SIDEBAR_GROUP_GAP, SIDEBAR_GROUP_LABEL_H, SIDEBAR_ITEM_GAP, SIDEBAR_ITEM_H, SIDEBAR_ITEM_W,
    SIDEBAR_PAD, SIDEBAR_TOP, STATUS_BAR_HEIGHT, STATUS_BAR_TOP, View,
};
use std::borrow::Cow;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ButtonStyle {
    Button(ButtonKind),
    #[allow(dead_code)]
    Tab(bool),
    SidebarItem(bool),
    #[allow(dead_code)]
    Segment(bool),
    Toggle(bool),
}

pub(super) struct Button {
    pub(super) bounds: [u32; 4],
    pub(super) label: Cow<'static, str>,
    pub(super) action: Action,
    pub(super) style: ButtonStyle,
    pub(super) toggle_label: Option<&'static str>,
    pub(super) disabled: bool,
}

impl Button {
    fn row(option: OptionButton, y: u32, x: u32, width: u32) -> Self {
        Self {
            bounds: [x, y, width, BUTTON_HEIGHT],
            label: Cow::Borrowed(option.0),
            action: option.1,
            style: ButtonStyle::Button(ButtonKind::Secondary),
            toggle_label: None,
            disabled: false,
        }
    }

    fn sidebar(label: Cow<'static, str>, page: Page, bounds: [u32; 4], active: bool) -> Self {
        Self {
            bounds,
            label,
            action: Action::Navigate(page),
            style: ButtonStyle::SidebarItem(active),
            toggle_label: None,
            disabled: false,
        }
    }

    fn with_style(mut self, style: ButtonStyle) -> Self {
        self.style = style;
        self
    }

    fn with_toggle_label(mut self, label: Option<&'static str>) -> Self {
        self.toggle_label = label;
        self
    }

    fn with_disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub(super) fn visual_left(&self) -> u32 {
        match self.toggle_label {
            Some(label) => self.bounds[0].saturating_sub(measure_text(label, SMALL_PX, false) + 8),
            None => self.bounds[0],
        }
    }
}

fn row_toggle_state(action: Action) -> Option<bool> {
    match action {
        Action::SetDarkMode(next)
        | Action::SetHostFeatures(next)
        | Action::SetWidgetsEnabled(next)
        | Action::SetLogin(next)
        | Action::SetNotifications(next)
        | Action::SetNotificationCategory(_, next)
        | Action::SetNotificationSound(next)
        | Action::SetCommandExposed(_, next)
        | Action::SetHaShortcutNotify(_, next)
        | Action::SetPluginEnabled(_, next) => Some(!next),
        Action::ShowTrayItem(item, next) if !item.shows_on_error() => Some(!next),
        _ => None,
    }
}

fn inline_toggle_label(action: Action) -> Option<&'static str> {
    match action {
        Action::SetDarkMode(_) => Some("Dark mode"),
        Action::SetCommandExposed(_, _) => Some("Expose"),
        Action::SetHaShortcutNotify(_, _) => Some("Notify"),
        _ => None,
    }
}

pub(super) fn buttons_for(view: &View, page: Page, height: u32) -> Vec<Button> {
    let mut buttons = Vec::with_capacity(20);
    push_header_and_tabs(&mut buttons, view, page);
    push_row_buttons(&mut buttons, view, page);
    push_footer_buttons(&mut buttons, view, page, height);
    buttons
}

pub(super) struct SidebarGroup {
    pub(super) heading: &'static str,
    pub(super) y: u32,
}

pub(super) type SidebarItem = (Cow<'static, str>, Page, [u32; 4]);

pub(super) fn sidebar_layout(view: &View) -> (Vec<SidebarGroup>, Vec<SidebarItem>, u32) {
    let mut groups = Vec::with_capacity(3);
    let mut items = Vec::with_capacity(12);
    let mut y = SIDEBAR_TOP;

    let mut push_group = |heading: &'static str, entries: Vec<(Cow<'static, str>, Page)>| {
        if !groups.is_empty() {
            y += SIDEBAR_GROUP_GAP;
        }
        groups.push(SidebarGroup { heading, y });
        y += SIDEBAR_GROUP_LABEL_H;
        for (label, page) in entries {
            items.push((
                label,
                page,
                [SIDEBAR_PAD, y, SIDEBAR_ITEM_W, SIDEBAR_ITEM_H],
            ));
            y += SIDEBAR_ITEM_H + SIDEBAR_ITEM_GAP;
        }
    };

    let mut plugin_entries: Vec<(Cow<'static, str>, Page)> = view
        .plugins
        .iter()
        .enumerate()
        .filter(|(_, p)| p.enabled && !p.ha_blocked && (p.has_capability("ui") || p.ui.is_some()))
        .take(MAX_SIDEBAR_PLUGINS)
        .map(|(idx, p)| (Cow::Owned(p.name.clone()), Page::Plugin(idx)))
        .collect();
    let manage_label = if plugin_entries.is_empty() {
        "Plugins"
    } else {
        "Manage plugins"
    };
    plugin_entries.push((Cow::Borrowed(manage_label), Page::Plugins));

    if view.host_features {
        push_group(
            "HOME ASSISTANT",
            vec![
                (Cow::Borrowed("Connections"), Page::Network),
                (
                    Cow::Borrowed("HA Entities"),
                    Page::Exposure { presets: false },
                ),
                (Cow::Borrowed("Commands"), Page::Commands),
                (Cow::Borrowed("Shortcuts"), Page::Shortcuts),
            ],
        );
        push_group("PLUGINS", plugin_entries);
        push_group("APP", vec![(Cow::Borrowed("Settings"), Page::Settings)]);
    } else {
        push_group("PLUGINS", plugin_entries);
        push_group("APP", vec![(Cow::Borrowed("Settings"), Page::Settings)]);
    }

    (groups, items, y)
}

pub(super) fn sidebar_min_height(view: &View) -> u32 {
    sidebar_layout(view).2 + 24
}

fn push_header_and_tabs(buttons: &mut Vec<Button>, view: &View, page: Page) {
    // Light/dark mode switch pinned in the top-right header.
    buttons.push(
        Button::row(
            ("Dark mode", Action::SetDarkMode(!view.dark_mode)),
            11,
            RIGHT - TOGGLE_W,
            TOGGLE_W,
        )
        .with_style(ButtonStyle::Toggle(view.dark_mode))
        .with_toggle_label(Some("Dark mode")),
    );
    if !page.onboarding() {
        if let Some((label, action)) = view.header_action() {
            let width = button_width(label, 24);
            buttons.push(Button::row(
                (label, action),
                STATUS_BAR_TOP + (STATUS_BAR_HEIGHT - BUTTON_HEIGHT) / 2,
                RIGHT - 12 - width,
                width,
            ));
        }
        let (_, nav_items, _) = sidebar_layout(view);
        for (label, nav_page, bounds) in nav_items {
            buttons.push(Button::sidebar(
                label,
                nav_page,
                bounds,
                page.same_nav(nav_page),
            ));
        }
    }
}

fn push_row_buttons(buttons: &mut Vec<Button>, view: &View, page: Page) {
    let content_right = page.content_right();
    if let Page::Plugin(idx) = page {
        if view
            .plugins
            .get(idx)
            .and_then(|p| p.ui.as_ref())
            .is_some_and(|doc| doc.hide_host_header)
        {
            return;
        }
        let back_w = button_width("<- Plugins", 20);
        buttons.push(Button::row(
            ("<- Plugins", Action::Navigate(Page::Plugins)),
            ROW_TOP_SETTINGS,
            CONTENT_LEFT,
            back_w,
        ));
        if view.plugins.get(idx).is_some_and(|p| p.ha_blocked) {
            let enable_w = button_width("Enable HA features", 20);
            buttons.push(Button::row(
                ("Enable HA features", Action::SetHostFeatures(true)),
                ROW_TOP_SETTINGS,
                content_right - enable_w,
                enable_w,
            ));
        } else if view.plugins.get(idx).is_some_and(|p| p.enabled) {
            let restart_w = button_width("Restart", 20);
            buttons.push(Button::row(
                ("Restart", Action::RestartPlugin(idx)),
                ROW_TOP_SETTINGS,
                content_right - restart_w,
                restart_w,
            ));
        }
        return;
    }
    let mut row_top = page.row_top();
    for (index, row) in view.rows(page).into_iter().enumerate() {
        let row_height = row.height(page, index);
        let y = row_top + (row_height - BUTTON_HEIGHT) / 2;
        row_top += row_height;
        let slots: Vec<(u32, u32)> = row
            .buttons
            .iter()
            .map(|&(label, action)| {
                if row_toggle_state(action).is_some() {
                    let prefix = inline_toggle_label(action)
                        .map_or(0, |lbl| measure_text(lbl, SMALL_PX, false) + 8);
                    let w = TOGGLE_W + 4;
                    (prefix, w)
                } else {
                    (0, button_width(label, 22))
                }
            })
            .collect();
        let total_w: u32 = slots
            .iter()
            .enumerate()
            .map(|(i, &(prefix, w))| prefix + w + if i + 1 < slots.len() { 8 } else { 0 })
            .sum();
        let mut x = content_right - 12 - total_w;
        for (option, (prefix, w)) in row.buttons.into_iter().zip(slots) {
            let ctrl_x = x + prefix;
            let style = if let Some(on) = row_toggle_state(option.1) {
                ButtonStyle::Toggle(on)
            } else if matches!(
                option.1,
                Action::RemoveCommand(_) | Action::RemoveHaShortcut(_) | Action::UninstallPlugin(_)
            ) {
                ButtonStyle::Button(ButtonKind::Destructive)
            } else if matches!(option.1, Action::InstallCatalogPlugin(_))
                || (option.1 == Action::EditHa
                    && page == Page::SetupConnections
                    && !view.ha_configured)
                || matches!(option.1, Action::ChooseSetupMode(mode) if mode == view.host_features)
            {
                ButtonStyle::Button(ButtonKind::Primary)
            } else {
                ButtonStyle::Button(ButtonKind::Secondary)
            };
            let disabled = matches!(option.1, Action::TestCommand(idx) if view.testing_command == Some(idx))
                || (matches!(option.1, Action::InstallCatalogPlugin(_))
                    && view.installing_plugin.is_some());
            buttons.push(
                Button::row(option, y, ctrl_x, w)
                    .with_style(style)
                    .with_toggle_label(inline_toggle_label(option.1))
                    .with_disabled(disabled),
            );
            x += prefix + w + 8;
        }
    }
}

fn push_footer_buttons(buttons: &mut Vec<Button>, view: &View, page: Page, height: u32) {
    let previous = match page {
        Page::SetupConnections => Some(Page::Welcome),
        Page::SetupExposure { custom: false } => Some(Page::SetupConnections),
        Page::SetupExposure { custom: true } => Some(Page::SetupExposure { custom: false }),
        Page::SetupPlugins => Some(if view.host_features {
            Page::SetupExposure { custom: false }
        } else {
            Page::Welcome
        }),
        Page::Finish => Some(Page::SetupPlugins),
        _ => None,
    };
    let footer = height - FOOTER_HEIGHT;
    let y = footer + 15;
    let mut left_x = page.content_left();
    let content_right = page.content_right();
    if let Some(previous) = previous {
        buttons.push(Button::row(
            ("Back", Action::Navigate(previous)),
            y,
            left_x,
            80,
        ));
        left_x += 88;
    }
    match page {
        Page::Commands if !view.failed => {
            let width = button_width("Add command", 26);
            buttons.push(
                Button::row(("Add command", Action::AddCommand), y, left_x, width)
                    .with_style(ButtonStyle::Button(ButtonKind::Primary)),
            );
            left_x += width + 8;
            if view.commands.len() > COMMANDS_PER_PAGE {
                if view.commands_offset > 0 {
                    let pw = button_width("Previous", 24);
                    buttons.push(Button::row(
                        (
                            "Previous",
                            Action::CommandsPage(
                                view.commands_offset.saturating_sub(COMMANDS_PER_PAGE),
                            ),
                        ),
                        y,
                        left_x,
                        pw,
                    ));
                    left_x += pw + 8;
                }
                if view.commands_offset + COMMANDS_PER_PAGE < view.commands.len() {
                    let nw = button_width("Next", 24);
                    buttons.push(Button::row(
                        (
                            "Next",
                            Action::CommandsPage(view.commands_offset + COMMANDS_PER_PAGE),
                        ),
                        y,
                        left_x,
                        nw,
                    ));
                    left_x += nw + 8;
                }
            }
        }
        Page::Shortcuts if !view.failed => {
            if view.ha_configured && view.ha_shortcuts_available {
                let width = button_width("Add shortcut", 26);
                buttons.push(
                    Button::row(("Add shortcut", Action::AddHaShortcut), y, left_x, width)
                        .with_style(ButtonStyle::Button(ButtonKind::Primary)),
                );
                left_x += width + 8;
            }
            if view.ha_bindings.len() > SHORTCUTS_PER_PAGE {
                if view.shortcuts_offset > 0 {
                    let pw = button_width("Previous", 24);
                    buttons.push(Button::row(
                        (
                            "Previous",
                            Action::ShortcutsPage(
                                view.shortcuts_offset.saturating_sub(SHORTCUTS_PER_PAGE),
                            ),
                        ),
                        y,
                        left_x,
                        pw,
                    ));
                    left_x += pw + 8;
                }
                if view.shortcuts_offset + SHORTCUTS_PER_PAGE < view.ha_bindings.len() {
                    let nw = button_width("Next", 24);
                    buttons.push(Button::row(
                        (
                            "Next",
                            Action::ShortcutsPage(view.shortcuts_offset + SHORTCUTS_PER_PAGE),
                        ),
                        y,
                        left_x,
                        nw,
                    ));
                    left_x += nw + 8;
                }
            }
        }
        Page::Exposure { presets: false } if !view.failed => {
            let width = button_width("Quick presets", 26);
            buttons.push(Button::row(
                (
                    "Quick presets",
                    Action::Navigate(Page::Exposure { presets: true }),
                ),
                y,
                left_x,
                width,
            ));
            left_x += width + 8;
        }
        Page::Exposure { presets: true } => {
            let width = button_width("Back to groups", 26);
            buttons.push(Button::row(
                (
                    "Back to groups",
                    Action::Navigate(Page::Exposure { presets: false }),
                ),
                y,
                left_x,
                width,
            ));
            left_x += width + 8;
        }
        Page::Notifications => {
            let back_width = button_width("Back", 26);
            buttons.push(Button::row(
                ("Back", Action::Navigate(Page::Settings)),
                y,
                left_x,
                back_width,
            ));
            left_x += back_width + 8;
            if view.notification != NotificationState::Unavailable {
                let test_width = button_width("Send test", 26);
                buttons.push(Button::row(
                    ("Send test", Action::TestNotification),
                    y,
                    left_x,
                    test_width,
                ));
                left_x += test_width + 8;
                let (toggle_text, next_enabled) = if view.notification_prefs.enabled {
                    ("Turn off all", false)
                } else {
                    ("Enable all", true)
                };
                let toggle_width = button_width(toggle_text, 26);
                buttons.push(Button::row(
                    (toggle_text, Action::SetNotifications(next_enabled)),
                    y,
                    left_x,
                    toggle_width,
                ));
                left_x += toggle_width + 8;
            }
        }
        Page::Tray | Page::Permissions => {
            let back_width = button_width("Back", 26);
            buttons.push(Button::row(
                ("Back", Action::Navigate(Page::Settings)),
                y,
                left_x,
                back_width,
            ));
            left_x += back_width + 8;
        }
        Page::Plugins | Page::SetupPlugins => {
            let open_w = button_width("Open plugins folder", 24);
            buttons.push(Button::row(
                ("Open plugins folder", Action::OpenPluginsFolder),
                y,
                left_x,
                open_w,
            ));
            left_x += open_w + 8;
            if page == Page::Plugins {
                let rescan_w = button_width("Rescan", 24);
                buttons.push(Button::row(
                    ("Rescan", Action::RescanPlugins),
                    y,
                    left_x,
                    rescan_w,
                ));
                left_x += rescan_w + 8;
            }
            let cat_w = button_width("Refresh catalog", 24);
            buttons.push(Button::row(
                ("Refresh catalog", Action::RefreshPluginCatalog),
                y,
                left_x,
                cat_w,
            ));
            left_x += cat_w + 8;
        }
        _ => {}
    }
    if view.has_issue() || matches!(page, Page::Settings | Page::Permissions | Page::Finish) {
        let width = button_width("Open log", 26);
        buttons.push(Button::row(("Open log", Action::OpenLog), y, left_x, width));
    }
    let (label, action, primary_cta) = match page {
        Page::Welcome => (
            "Continue",
            Action::Navigate(if view.host_features {
                Page::SetupConnections
            } else {
                Page::SetupPlugins
            }),
            true,
        ),
        Page::SetupConnections => (
            "Continue",
            Action::Navigate(Page::SetupExposure { custom: false }),
            true,
        ),
        Page::SetupExposure { .. } => ("Continue", Action::Navigate(Page::SetupPlugins), true),
        Page::SetupPlugins => ("Continue", Action::Navigate(Page::Finish), true),
        Page::Finish => ("Finish setup", Action::FinishSetup, true),
        _ => ("Close", Action::Close, false),
    };
    let width = button_width(label, 30);
    buttons.push(
        Button::row((label, action), y, content_right - width, width).with_style(
            ButtonStyle::Button(if primary_cta {
                ButtonKind::Primary
            } else {
                ButtonKind::Secondary
            }),
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_hides_host_group_when_host_features_disabled() {
        let view = super::super::tests::test_view_for_layout(false);
        let (groups, items, _) = sidebar_layout(&view);
        assert!(groups.iter().all(|g| g.heading != "HOME ASSISTANT"));
        assert!(items.iter().any(|(_, p, _)| *p == Page::Plugins));
        assert!(items.iter().any(|(_, p, _)| *p == Page::Settings));
        assert!(items.iter().all(|(_, p, _)| !matches!(
            p,
            Page::Exposure { .. }
                | Page::Commands
                | Page::Shortcuts
                | Page::Tray
                | Page::Permissions
        )));
    }
}
