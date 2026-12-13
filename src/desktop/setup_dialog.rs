mod layout;
mod render;
mod rows;

use layout::{Button, buttons_for};
use render::{PaintInput, paint};
pub use rows::notification_summary;

use super::dialog_canvas::{
    BadgeTone, Canvas, MessageTone, ThemeMode, hit_test, logical_cursor, palette,
};
use super::focus_target::{Kind, Target};
use super::indicator::{TrayItem, Visibility};
use super::mqtt_dialog::Group;
use super::notifications::{NotificationCategory, NotificationPreferences};
use crate::{
    agent::{MqttStatus, Status},
    mqtt_config::{CustomCommand, ExposurePreset},
    privacy::MicState,
    shortcut_config::HaBinding,
};
use anyhow::{Result, anyhow};
use std::{borrow::Cow, num::NonZeroU32, rc::Rc};
use tao::{
    dpi::LogicalSize,
    event::{ElementState, WindowEvent},
    event_loop::EventLoopWindowTarget,
    keyboard::{KeyCode, ModifiersState},
    window::{CursorIcon, Theme, Window},
};

const W: u32 = 820;
const LEFT: u32 = 24;
const RIGHT: u32 = W - LEFT;
const STATUS_BAR_TOP: u32 = 50;
const STATUS_BAR_HEIGHT: u32 = 46;
const TABS_TOP: u32 = 108;
const TAB_HEIGHT: u32 = 34;
const ROW_TOP_SETTINGS: u32 = 156;
const ROW_TOP_SUBPAGE: u32 = 182;
const ROW_TOP_ONBOARDING: u32 = 104;
const ROW_TOP_FOCUS: u32 = 118;
const ROW_HEIGHT: u32 = 76;
const FOOTER_HEIGHT: u32 = 62;
const SETTINGS_MIN_HEIGHT: u32 = 560;
const BUTTON_HEIGHT: u32 = 34;
const WELCOME_HELP_GAP: u32 = 22;
const WELCOME_HELP_LINE_HEIGHT: u32 = 22;
const TARGETS_PER_PAGE: usize = 5;
const COMMANDS_PER_PAGE: usize = 5;
const SHORTCUTS_PER_PAGE: usize = 4;
const PINNED_SHORTCUT_HEIGHT: u32 = 76;
const SHORTCUTS_LIST_GAP: u32 = 34;

const TRAY_TAB_LABEL: &str = if cfg!(target_os = "macos") {
    "Menu bar"
} else {
    "System tray"
};

const TABS: [(Page, &str); 7] = [
    (Page::Network, "Connections"),
    (Page::Exposure { presets: false }, "HA Entities"),
    (Page::Commands, "Commands"),
    (Page::Microphone, "Door privacy"),
    (Page::Shortcuts, "Shortcuts"),
    (Page::Tray, TRAY_TAB_LABEL),
    (Page::Permissions, "Permissions"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Welcome,
    SetupExposure {
        custom: bool,
    },
    SetupPrivacy,
    Finish,
    Network,
    Permissions,
    Exposure {
        presets: bool,
    },
    Commands,
    Shortcuts,
    Microphone,
    Tray,
    Notifications,
    FocusTargets {
        setup: bool,
        kind: Kind,
        offset: usize,
    },
}

impl Page {
    fn onboarding(self) -> bool {
        matches!(
            self,
            Self::Welcome
                | Self::SetupExposure { .. }
                | Self::SetupPrivacy
                | Self::Finish
                | Self::FocusTargets { .. }
        )
    }

    fn row_top(self) -> u32 {
        match self {
            Self::FocusTargets { .. } => ROW_TOP_FOCUS,
            Self::Notifications | Self::Exposure { presets: true } => ROW_TOP_SUBPAGE,
            p if p.onboarding() => ROW_TOP_ONBOARDING,
            _ => ROW_TOP_SETTINGS,
        }
    }

    fn subpage_breadcrumb(self) -> Option<&'static str> {
        match self {
            Self::Notifications => Some("Permissions  /  Desktop notifications"),
            Self::Exposure { presets: true } => Some("HA Entities  /  Quick presets"),
            _ => None,
        }
    }

    fn onboarding_step(self) -> Option<u32> {
        match self {
            Self::Welcome => Some(1),
            Self::SetupExposure { .. } => Some(2),
            Self::SetupPrivacy => Some(3),
            Self::Finish => Some(4),
            _ => None,
        }
    }

    fn minimum_row_height(self) -> u32 {
        match self {
            Self::Notifications => 52,
            Self::Tray | Self::FocusTargets { .. } => 56,
            Self::Commands => 64,
            Self::Shortcuts => 62,
            Self::Exposure { .. }
            | Self::SetupExposure { .. }
            | Self::Permissions
            | Self::Finish => 62,
            _ => ROW_HEIGHT,
        }
    }

    fn same_tab(self, tab: Self) -> bool {
        self == tab
            || matches!(
                (self, tab),
                (Self::Exposure { .. }, Self::Exposure { .. })
                    | (Self::Notifications, Self::Permissions)
                    | (Self::Permissions, Self::Notifications)
            )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Close,
    Navigate(Page),
    FinishSetup,
    OpenLog,
    SetDarkMode(bool),
    SetMicrophone(bool),
    RetryAudio,
    #[cfg(any(windows, target_os = "macos"))]
    SoundSettings,
    SetLogin(bool),
    ChangeShortcut,
    DisableShortcut,
    AddHaShortcut,
    EditHaShortcutKeys(usize),
    EditHaShortcutTarget(usize),
    SetHaShortcutNotify(usize, bool),
    RemoveHaShortcut(usize),
    ShortcutsPage(usize),
    #[cfg(any(windows, target_os = "macos"))]
    LoginSettings,
    SetNotifications(bool),
    SetNotificationCategory(NotificationCategory, bool),
    SetNotificationSound(bool),
    TestNotification,
    #[cfg(any(windows, target_os = "macos"))]
    NotificationSettings,
    #[cfg(windows)]
    TaskbarSettings,
    EditHa,
    EditProtection,
    SetDoorProtection(bool),
    SetMicOverride(bool),
    ChooseFocusTarget,
    SetFocusTarget(Option<usize>),
    SetRestoreFocus(bool),
    EditExposure(Group),
    AddCommand,
    EditCommand(usize),
    TestCommand(usize),
    SetCommandExposed(usize, bool),
    RemoveCommand(usize),
    CommandsPage(usize),
    ApplyPreset(ExposurePreset),
    ShowTrayItem(TrayItem, bool),
    EditMqtt,
    EditPower,
    RetryMqtt,
    #[cfg(target_os = "macos")]
    LocalNetworkSettings,
    #[cfg(target_os = "macos")]
    MediaPermissionSettings,
    #[cfg(target_os = "macos")]
    AutomationSettings,
}

impl Action {
    fn same_control(self, other: Self) -> bool {
        self == other
            || match (self, other) {
                (Self::ShowTrayItem(item, _), Self::ShowTrayItem(other, _)) => item == other,
                (
                    Self::SetNotificationCategory(cat, _),
                    Self::SetNotificationCategory(other, _),
                ) => cat == other,
                (Self::SetCommandExposed(i, _), Self::SetCommandExposed(j, _))
                | (Self::SetHaShortcutNotify(i, _), Self::SetHaShortcutNotify(j, _)) => i == j,
                (Self::SetDarkMode(_), Self::SetDarkMode(_))
                | (Self::SetDoorProtection(_), Self::SetDoorProtection(_))
                | (Self::SetMicrophone(_), Self::SetMicrophone(_))
                | (Self::SetMicOverride(_), Self::SetMicOverride(_))
                | (Self::SetRestoreFocus(_), Self::SetRestoreFocus(_))
                | (Self::SetLogin(_), Self::SetLogin(_))
                | (Self::SetNotifications(_), Self::SetNotifications(_))
                | (Self::SetNotificationSound(_), Self::SetNotificationSound(_)) => true,
                _ => false,
            }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NotificationState {
    Available,
    Unavailable,
    #[cfg(target_os = "macos")]
    Checking,
    #[cfg(target_os = "macos")]
    Ask,
    #[cfg(any(windows, target_os = "macos"))]
    SystemOff,
    #[cfg(target_os = "macos")]
    BannersOff,
    #[cfg(target_os = "macos")]
    SystemUnknown,
}

type OptionButton = (&'static str, Action);
type Buttons = Vec<OptionButton>;

pub struct View {
    pub status: Option<Status>,
    pub failed: bool,
    pub dark_mode: bool,
    pub login: (&'static str, Option<OptionButton>),
    pub notification: NotificationState,
    pub notification_prefs: NotificationPreferences,
    pub notification_summary: String,
    pub shortcut: ShortcutRow,
    pub ha_bindings: Vec<HaBinding>,
    pub ha_shortcuts_available: bool,
    pub shortcuts_offset: usize,
    pub confirm_remove_shortcut: Option<usize>,
    pub ha_configured: bool,
    pub ha_check: Option<bool>,
    pub door_sensor: Option<String>,
    pub door_enabled: bool,
    pub allow_mic_override: bool,
    pub focus_target: Option<Target>,
    pub restore_focus: bool,
    pub focus_targets: Option<Result<Vec<Target>, String>>,
    pub exposure: [String; Group::ALL.len()],
    pub exposure_summary: String,
    pub commands: Vec<CustomCommand>,
    pub commands_offset: usize,
    pub confirm_remove_command: Option<usize>,
    pub testing_command: Option<usize>,
    pub preset: Option<ExposurePreset>,
    pub tray: Visibility,
    #[cfg(target_os = "macos")]
    pub media_permission: Option<bool>,
    #[cfg(target_os = "macos")]
    pub automation_permission: Option<bool>,
    pub ha_feedback: String,
}

#[derive(Default)]
pub struct ShortcutRow {
    pub detail: String,
    pub editable: bool,
    pub enabled: bool,
}

impl View {
    pub fn set_commands(&mut self, commands: Vec<CustomCommand>) {
        self.commands = commands;
        self.confirm_remove_command = None;
        if self.commands_offset >= self.commands.len() {
            self.commands_offset =
                self.commands.len().saturating_sub(1) / COMMANDS_PER_PAGE * COMMANDS_PER_PAGE;
        }
    }

    pub fn set_ha_bindings(&mut self, bindings: Vec<HaBinding>) {
        self.ha_bindings = bindings;
        self.confirm_remove_shortcut = None;
        if self.shortcuts_offset >= self.ha_bindings.len() {
            self.shortcuts_offset =
                self.ha_bindings.len().saturating_sub(1) / SHORTCUTS_PER_PAGE * SHORTCUTS_PER_PAGE;
        }
    }

    fn targets(&self, kind: Kind) -> impl Iterator<Item = (usize, &Target)> {
        self.focus_targets
            .iter()
            .filter_map(|result| result.as_ref().ok())
            .flatten()
            .enumerate()
            .filter(move |(_, target)| target.kind() == kind)
    }

    fn height(&self, page: Page) -> u32 {
        let end = self.rows_end(page);
        let footer = if page == Page::Welcome {
            end + WELCOME_HELP_GAP + 2 * WELCOME_HELP_LINE_HEIGHT + 24
        } else {
            (end + 26).max(270)
        };
        let total = footer + FOOTER_HEIGHT;
        if !page.onboarding() {
            total.max(SETTINGS_MIN_HEIGHT)
        } else {
            total
        }
    }

    fn rows_end(&self, page: Page) -> u32 {
        let extra = if page == Page::Shortcuts {
            SHORTCUTS_LIST_GAP
        } else {
            0
        };
        page.row_top()
            + extra
            + self
                .rows(page)
                .iter()
                .enumerate()
                .map(|(i, row)| row.height(page, i))
                .sum::<u32>()
    }

    fn has_issue(&self) -> bool {
        if self.failed {
            return true;
        }
        let Some(status) = &self.status else {
            return false;
        };
        matches!(status.mic, MicState::Error | MicState::Unknown)
            || status.ha_offline
            || matches!(
                status.mqtt,
                MqttStatus::Unreachable
                    | MqttStatus::ConnectionFailed
                    | MqttStatus::SubscriptionFailed
            )
            || matches!(
                status.ha,
                crate::home_assistant::HaStatus::Offline
                    | crate::home_assistant::HaStatus::AuthenticationFailed
            )
    }
}

struct Row<'a> {
    title: Cow<'a, str>,
    detail: [Cow<'a, str>; 2],
    detail_tone: MessageTone,
    status: Option<(&'static str, BadgeTone)>,
    buttons: Buttons,
}

impl<'a> Row<'a> {
    fn simple(
        title: &'a str,
        detail: [&'a str; 2],
        detail_tone: MessageTone,
        status: Option<(&'static str, BadgeTone)>,
        buttons: Buttons,
    ) -> Self {
        Self {
            title: Cow::Borrowed(title),
            detail: [Cow::Borrowed(detail[0]), Cow::Borrowed(detail[1])],
            detail_tone,
            status,
            buttons,
        }
    }

    fn height(&self, page: Page, index: usize) -> u32 {
        if page == Page::Shortcuts && index == 0 {
            return PINNED_SHORTCUT_HEIGHT;
        }
        if self.detail[1].is_empty() {
            page.minimum_row_height()
        } else {
            ROW_HEIGHT
        }
    }
}

pub struct Dialog {
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    pub window: Rc<Window>,
    canvas: Canvas,
    pub view: View,
    page: Page,
    height: u32,
    theme_mode: ThemeMode,
    system_theme: Theme,
    focus: Action,
    hovered: Option<Action>,
    pressed: Option<Action>,
    hit_boxes: Vec<([u32; 4], Action)>,
    cursor: (f64, f64),
    modifiers: ModifiersState,
    feedback: String,
}

impl Dialog {
    pub fn new<T: 'static>(
        target: &EventLoopWindowTarget<T>,
        mut view: View,
        page: Page,
        theme_mode: ThemeMode,
    ) -> Result<Self> {
        let height = view.height(page);
        let builder = super::dialog_canvas::dialog_window(
            if page.onboarding() {
                "Welcome to HexaAgent"
            } else {
                "HexaAgent Settings"
            },
            W,
            height,
            theme_mode,
        );
        let window = Rc::new(builder.build(target)?);
        super::dialog_canvas::center_window(&window);
        let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow!("{e}"))?;
        let surface =
            softbuffer::Surface::new(&context, window.clone()).map_err(|e| anyhow!("{e}"))?;
        let system_theme = window.theme();
        let resolved = theme_mode.resolve(system_theme);
        let mut canvas = Canvas::new(W, height, palette::BACKGROUND);
        canvas.set_theme(resolved);
        view.dark_mode = resolved == Theme::Dark;
        let dialog = Self {
            surface,
            window,
            canvas,
            view,
            page,
            height,
            theme_mode,
            system_theme,
            focus: if page.onboarding() {
                Action::EditHa
            } else {
                Action::Navigate(page)
            },
            hovered: None,
            pressed: None,
            hit_boxes: Vec::with_capacity(24),
            cursor: (0.0, 0.0),
            modifiers: ModifiersState::empty(),
            feedback: String::new(),
        };
        dialog.show();
        Ok(dialog)
    }

    pub fn set_theme_mode(&mut self, theme_mode: ThemeMode) {
        self.theme_mode = theme_mode;
        self.window.set_theme(theme_mode.window_override());
        let resolved = theme_mode.resolve(self.system_theme);
        self.canvas.set_theme(resolved);
        self.view.dark_mode = resolved == Theme::Dark;
        self.window.request_redraw();
    }

    pub fn show(&self) {
        super::dialog_canvas::focus_window(&self.window);
    }

    pub fn navigate(&mut self, page: Page) {
        let _ = self.activate(Action::Navigate(page));
        self.show();
    }

    pub fn return_after_ha_connection(&self) -> bool {
        matches!(
            self.page,
            Page::Welcome | Page::SetupPrivacy | Page::Microphone
        )
    }

    pub fn begin_focus_picker(&mut self) {
        let setup = matches!(
            self.page,
            Page::SetupPrivacy | Page::FocusTargets { setup: true, .. }
        );
        let kind = match self.page {
            Page::FocusTargets { kind, .. } => kind,
            _ => Kind::App,
        };
        self.view.focus_targets = None;
        self.activate(Action::Navigate(Page::FocusTargets {
            setup,
            kind,
            offset: 0,
        }));
        self.focus = Action::ChooseFocusTarget;
    }

    pub fn show_focus_targets(&mut self, result: Result<Vec<Target>, String>) {
        if matches!(self.page, Page::FocusTargets { .. }) {
            self.view.focus_targets = Some(result);
            self.window.request_redraw();
        }
    }

    pub fn finish_focus_picker(&mut self) {
        if let Page::FocusTargets { setup, .. } = self.page {
            self.view.focus_targets = None;
            self.activate(Action::Navigate(if setup {
                Page::SetupPrivacy
            } else {
                Page::Microphone
            }));
        }
    }

    pub fn feedback(&mut self, message: impl Into<String>) {
        self.feedback = message.into();
        self.window.request_redraw();
    }

    fn buttons(&self) -> Vec<Button> {
        buttons_for(&self.view, self.page, self.height)
    }

    fn activate(&mut self, action: Action) -> Option<Action> {
        if !matches!(action, Action::RemoveCommand(_)) {
            self.view.confirm_remove_command = None;
        }
        if !matches!(action, Action::RemoveHaShortcut(_)) {
            self.view.confirm_remove_shortcut = None;
        }
        match action {
            Action::Navigate(page) => {
                if matches!(self.page, Page::FocusTargets { .. })
                    && !matches!(page, Page::FocusTargets { .. })
                {
                    self.view.focus_targets = None;
                }
                self.page = page;
                self.resize_to_content();
                self.feedback.clear();
                self.focus = match page {
                    Page::Welcome => Action::EditHa,
                    Page::SetupExposure { custom: false } => {
                        Action::ApplyPreset(ExposurePreset::Recommended)
                    }
                    Page::SetupExposure { custom: true } => Action::EditExposure(Group::MicCamera),
                    Page::SetupPrivacy => Action::Navigate(Page::Finish),
                    Page::Finish => Action::FinishSetup,
                    _ => action,
                };
                self.window.request_redraw();
                None
            }
            Action::CommandsPage(offset) => {
                self.view.commands_offset = offset;
                self.resize_to_content();
                self.window.request_redraw();
                None
            }
            Action::ShortcutsPage(offset) => {
                self.view.shortcuts_offset = offset;
                self.resize_to_content();
                self.window.request_redraw();
                None
            }
            Action::RemoveCommand(index) => {
                if self.view.confirm_remove_command != Some(index) {
                    self.view.confirm_remove_command = Some(index);
                    let name = self
                        .view
                        .commands
                        .get(index)
                        .map_or("this command", |c| c.name.trim());
                    self.feedback = format!("Click Confirm remove again to delete '{name}'.");
                    self.window.request_redraw();
                    None
                } else {
                    self.view.confirm_remove_command = None;
                    Some(Action::RemoveCommand(index))
                }
            }
            Action::RemoveHaShortcut(index) => {
                if self.view.confirm_remove_shortcut != Some(index) {
                    self.view.confirm_remove_shortcut = Some(index);
                    let chord = self
                        .view
                        .ha_bindings
                        .get(index)
                        .map_or("this shortcut", |b| b.chord.as_str());
                    self.feedback = format!("Click Confirm remove again to delete '{chord}'.");
                    self.window.request_redraw();
                    None
                } else {
                    self.view.confirm_remove_shortcut = None;
                    Some(Action::RemoveHaShortcut(index))
                }
            }
            _ => Some(action),
        }
    }

    fn hit_action(&self) -> Option<Action> {
        let (x, y) = logical_cursor(self.cursor, self.window.inner_size(), W, self.height);
        self.hit_boxes
            .iter()
            .find(|(bounds, _)| hit_test(*bounds, x, y))
            .map(|(_, action)| *action)
    }

    pub fn input(&mut self, event: WindowEvent<'_>) -> Option<Action> {
        use WindowEvent::*;
        match event {
            CloseRequested => return Some(Action::Close),
            ThemeChanged(theme) => {
                if self.theme_mode == ThemeMode::System {
                    self.system_theme = theme;
                }
                let resolved = self.theme_mode.resolve(self.system_theme);
                self.canvas.set_theme(resolved);
                self.view.dark_mode = resolved == Theme::Dark;
                self.window.request_redraw();
            }
            Focused(false) => {
                self.modifiers = ModifiersState::empty();
                self.pressed = None;
            }
            ModifiersChanged(modifiers) => self.modifiers = modifiers,
            CursorLeft { .. } => {
                if self.hovered.take().is_some() || self.pressed.take().is_some() {
                    self.window.set_cursor_icon(CursorIcon::Default);
                    self.window.request_redraw();
                }
            }
            CursorMoved { position, .. } => {
                self.cursor = (position.x, position.y);
                let next = self.hit_action();
                if next != self.hovered {
                    self.hovered = next;
                    self.window.set_cursor_icon(if next.is_some() {
                        CursorIcon::Hand
                    } else {
                        CursorIcon::Default
                    });
                    self.window.request_redraw();
                }
            }
            MouseInput {
                state: ElementState::Pressed,
                button: tao::event::MouseButton::Left,
                ..
            } => {
                self.pressed = self.hit_action();
                if self.pressed.is_some() {
                    self.window.request_redraw();
                }
            }
            MouseInput {
                state: ElementState::Released,
                button: tao::event::MouseButton::Left,
                ..
            } => {
                let was_pressed = self.pressed.take();
                if let Some(action) = self.hit_action() {
                    self.focus = action;
                    self.window.request_redraw();
                    return self.activate(action);
                } else if was_pressed.is_some() {
                    self.window.request_redraw();
                }
            }
            KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if event.state == ElementState::Pressed && !event.repeat => {
                let buttons: Vec<_> = self.buttons().into_iter().filter(|b| !b.disabled).collect();
                let active = buttons
                    .iter()
                    .position(|b| b.action.same_control(self.focus))
                    .unwrap_or(buttons.len() - 1);
                match event.physical_key {
                    KeyCode::Escape
                        if self.view.confirm_remove_command.is_some()
                            || self.view.confirm_remove_shortcut.is_some() =>
                    {
                        self.view.confirm_remove_command = None;
                        self.view.confirm_remove_shortcut = None;
                        self.feedback.clear();
                        self.window.request_redraw();
                    }
                    KeyCode::Escape if matches!(self.page, Page::FocusTargets { .. }) => {
                        self.finish_focus_picker();
                    }
                    KeyCode::Escape if self.page == Page::Notifications => {
                        let _ = self.activate(Action::Navigate(Page::Permissions));
                    }
                    KeyCode::Escape => return Some(Action::Close),
                    KeyCode::Tab => {
                        let step = if self.modifiers.shift_key() {
                            buttons.len() - 1
                        } else {
                            1
                        };
                        self.focus = buttons[(active + step) % buttons.len()].action;
                        self.window.request_redraw();
                    }
                    KeyCode::Space | KeyCode::Enter | KeyCode::NumpadEnter => {
                        return self.activate(buttons[active].action);
                    }
                    _ => (),
                }
            }
            Resized(_) | ScaleFactorChanged { .. } => self.window.request_redraw(),
            _ => (),
        }
        None
    }

    fn resize_to_content(&mut self) {
        let height = self.view.height(self.page);
        if height != self.height {
            self.height = height;
            let pal = self.canvas.palette();
            self.canvas = Canvas::new(W, height, pal.background);
            self.canvas.set_palette(pal);
            self.window.set_inner_size(LogicalSize::new(W, height));
        }
    }

    pub fn draw(&mut self) -> Result<()> {
        self.resize_to_content();
        let size = self.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        let buttons = self.buttons();
        self.hit_boxes.clear();
        self.hit_boxes.extend(
            buttons
                .iter()
                .filter(|b| !b.disabled)
                .map(|b| (b.bounds, b.action)),
        );
        self.surface.resize(w, h).map_err(|e| anyhow!("{e}"))?;
        let mut buffer = self.surface.buffer_mut().map_err(|e| anyhow!("{e}"))?;
        paint(
            &mut self.canvas,
            PaintInput {
                view: &self.view,
                page: self.page,
                height: self.height,
                buttons: &buttons,
                current_focus: self.focus,
                hovered: self.hovered,
                pressed: self.pressed,
                feedback_text: &self.feedback,
                physical_w: w.get(),
                physical_h: h.get(),
            },
        );
        self.canvas.copy_scaled_to(&mut buffer, w.get(), h.get());
        self.canvas.release_pixels();
        buffer.present().map_err(|e| anyhow!("{e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::home_assistant::Action as HaAction;

    fn sample_commands() -> Vec<CustomCommand> {
        vec![
            CustomCommand {
                id: "open_ha".into(),
                name: "Open Home Assistant".into(),
                icon: None,
                enabled: true,
                url: Some("https://homeassistant.local:8123".into()),
                program: None,
                args: Vec::new(),
                working_dir: None,
                keys: None,
                timeout_secs: None,
            },
            CustomCommand {
                id: "discord_mute".into(),
                name: "Toggle Discord Mute".into(),
                icon: None,
                enabled: true,
                url: None,
                program: None,
                args: Vec::new(),
                working_dir: None,
                keys: Some("Cmd+Shift+M".into()),
                timeout_secs: None,
            },
            CustomCommand {
                id: "backup".into(),
                name: "Run Nightly Backup".into(),
                icon: None,
                enabled: false,
                url: None,
                program: Some("/usr/local/bin/backup.sh".into()),
                args: vec!["--quick".into()],
                working_dir: None,
                keys: None,
                timeout_secs: Some(60),
            },
        ]
    }

    fn sample_bindings() -> Vec<HaBinding> {
        vec![
            HaBinding {
                chord: "Cmd+Shift+L".into(),
                entity_id: "light.desk_lamp".into(),
                action: HaAction::Toggle,
                notify: true,
            },
            HaBinding {
                chord: "Cmd+Shift+F".into(),
                entity_id: "switch.office_fan".into(),
                action: HaAction::Off,
                notify: false,
            },
        ]
    }

    #[test]
    fn setup_distinguishes_missing_inputs_and_respects_protection() {
        let mut view = View {
            status: None,
            failed: false,
            dark_mode: false,
            login: ("Off", None),
            notification: NotificationState::Available,
            notification_prefs: NotificationPreferences {
                enabled: false,
                ..Default::default()
            },
            notification_summary: notification_summary(NotificationPreferences::default()),
            shortcut: ShortcutRow::default(),
            ha_bindings: sample_bindings(),
            ha_shortcuts_available: true,
            shortcuts_offset: 0,
            confirm_remove_shortcut: None,
            ha_configured: true,
            ha_check: None,
            door_sensor: None,
            door_enabled: false,
            allow_mic_override: false,
            focus_target: None,
            restore_focus: false,
            focus_targets: None,
            exposure: std::array::from_fn(|_| String::new()),
            exposure_summary: String::new(),
            commands: sample_commands(),
            commands_offset: 0,
            confirm_remove_command: None,
            testing_command: None,
            preset: None,
            tray: Visibility::default(),
            #[cfg(target_os = "macos")]
            media_permission: None,
            #[cfg(target_os = "macos")]
            automation_permission: None,
            ha_feedback: String::new(),
        };
        assert_eq!(view.microphone().0, "Checking your microphone...");
        view.status = Some(Status::default());
        assert!(
            view.microphone()
                .2
                .iter()
                .any(|(_, action)| *action == Action::RetryAudio)
        );
        let mut unmuted = Status {
            mic: MicState::Enabled,
            capture: crate::audio::Capture {
                complete: true,
                ..Default::default()
            },
            ..Status::default()
        };
        view.status = Some(unmuted.clone());
        assert_eq!(view.microphone().0, "Idle");
        assert!(view.header_action() == Some(("Mute mic", Action::SetMicrophone(false))));
        unmuted.capture_active = true;
        view.status = Some(unmuted.clone());
        assert_eq!(view.microphone().0, "In use");
        assert_eq!(
            view.status_badges()[0],
            ("Mic", "In use", BadgeTone::Accent)
        );
        unmuted.capture_active = false;
        unmuted.capture.complete = false;
        view.status = Some(unmuted);
        assert_eq!(view.microphone().0, "Usage unknown");
        view.status = Some(Status {
            mic: MicState::Muted,
            locked: true,
            mqtt: MqttStatus::Connected,
            ..Status::default()
        });
        assert!(view.microphone().2.is_empty());
        assert_eq!(view.mqtt().0, "MQTT connected");
        let actions = |view: &View, page| {
            view.rows(page)
                .into_iter()
                .flat_map(|row| row.buttons.into_iter().map(|(_, action)| action))
                .collect::<Vec<_>>()
        };
        assert!(actions(&view, Page::Welcome).contains(&Action::EditHa));
        assert!(actions(&view, Page::Welcome).contains(&Action::EditMqtt));
        assert!(
            actions(&view, Page::SetupExposure { custom: false })
                .contains(&Action::ApplyPreset(ExposurePreset::Recommended))
        );
        assert!(actions(&view, Page::SetupExposure { custom: false }).contains(&Action::EditPower));
        assert!(actions(&view, Page::SetupExposure { custom: true }).contains(&Action::EditPower));
        assert!(actions(&view, Page::Exposure { presets: false }).contains(&Action::EditPower));

        // Commands page: no Home Assistant delivery row, directly lists commands with inline controls.
        let cmd_rows = view.rows(Page::Commands);
        assert_eq!(cmd_rows.len(), 3);
        assert!(
            !cmd_rows
                .iter()
                .any(|r| r.title == "Home Assistant delivery")
        );
        assert!(actions(&view, Page::Commands).contains(&Action::EditCommand(0)));
        assert!(actions(&view, Page::Commands).contains(&Action::TestCommand(0)));
        assert!(actions(&view, Page::Commands).contains(&Action::SetCommandExposed(0, false)));
        assert!(actions(&view, Page::Commands).contains(&Action::RemoveCommand(0)));
        let cmd_buttons = buttons_for(&view, Page::Commands, view.height(Page::Commands));
        assert!(cmd_buttons.iter().any(|b| b.action == Action::AddCommand));
        assert!(
            cmd_buttons
                .iter()
                .any(|b| b.action == Action::SetDarkMode(true))
        );

        // Shortcuts page: Microphone shortcut pinned at index 0, HA shortcuts directly under it.
        let sc_rows = view.rows(Page::Shortcuts);
        assert_eq!(sc_rows.len(), 3);
        assert_eq!(sc_rows[0].title, "Microphone shortcut");
        assert_eq!(sc_rows[1].title, "Cmd+Shift+L");
        assert_eq!(sc_rows[2].title, "Cmd+Shift+F");
        assert!(actions(&view, Page::Shortcuts).contains(&Action::EditHaShortcutKeys(0)));
        assert!(actions(&view, Page::Shortcuts).contains(&Action::EditHaShortcutTarget(0)));
        assert!(actions(&view, Page::Shortcuts).contains(&Action::SetHaShortcutNotify(0, false)));
        assert!(actions(&view, Page::Shortcuts).contains(&Action::RemoveHaShortcut(0)));
        let sc_buttons = buttons_for(&view, Page::Shortcuts, view.height(Page::Shortcuts));
        assert!(sc_buttons.iter().any(|b| b.action == Action::AddHaShortcut));

        view.ha_configured = false;
        assert!(actions(&view, Page::Microphone).contains(&Action::EditHa));
        assert!(actions(&view, Page::SetupPrivacy).contains(&Action::SetMicOverride(true)));
        assert!(actions(&view, Page::SetupPrivacy).contains(&Action::ChooseFocusTarget));
        assert!(actions(&view, Page::Microphone).contains(&Action::ChooseFocusTarget));
        assert!(!actions(&view, Page::Finish).contains(&Action::EditMqtt));
        assert!(actions(&view, Page::Tray).contains(&Action::ShowTrayItem(
            TrayItem::CameraUse,
            !view.tray.get(TrayItem::CameraUse),
        )));
        assert!(actions(&view, Page::Permissions).contains(&Action::Navigate(Page::Notifications)));
        assert!(
            actions(&view, Page::Notifications).contains(&Action::SetNotificationCategory(
                NotificationCategory::CameraUse,
                !view.notification_prefs.get(NotificationCategory::CameraUse),
            ))
        );
        assert!(actions(&view, Page::Notifications).contains(&Action::SetNotificationSound(true)));
        view.failed = true;
        assert!(view.mqtt().1.is_empty());
        assert!(view.header_action() == Some(("Open log", Action::OpenLog)));
    }

    #[test]
    fn renders_all_key_pages_at_hidpi_without_overflow() {
        let view = View {
            status: Some(Status {
                mic: MicState::Enabled,
                capture: crate::audio::Capture {
                    complete: true,
                    ..Default::default()
                },
                mqtt: MqttStatus::Connected,
                ha: crate::home_assistant::HaStatus::Connected,
                door_protection: true,
                fresh: true,
                ..Status::default()
            }),
            failed: false,
            dark_mode: false,
            login: (
                "Starts when you sign in",
                Some(("Turn off", Action::SetLogin(false))),
            ),
            notification: NotificationState::Available,
            notification_prefs: NotificationPreferences::default(),
            notification_summary: notification_summary(NotificationPreferences::default()),
            shortcut: ShortcutRow {
                detail: "Cmd+Shift+M".into(),
                editable: true,
                enabled: true,
            },
            ha_bindings: sample_bindings(),
            ha_shortcuts_available: true,
            shortcuts_offset: 0,
            confirm_remove_shortcut: None,
            ha_configured: true,
            ha_check: Some(true),
            door_sensor: Some("binary_sensor.office_door".into()),
            door_enabled: true,
            allow_mic_override: true,
            focus_target: None,
            restore_focus: false,
            focus_targets: None,
            exposure: [
                "1 of 3 enabled".into(),
                "5 of 6 enabled".into(),
                "3 of 6 enabled".into(),
                "3 of 10 enabled, every 30 s".into(),
            ],
            exposure_summary: "12 of 25 entities enabled".into(),
            commands: sample_commands(),
            commands_offset: 0,
            confirm_remove_command: None,
            testing_command: None,
            preset: Some(ExposurePreset::Recommended),
            tray: Visibility::default(),
            #[cfg(target_os = "macos")]
            media_permission: Some(true),
            #[cfg(target_os = "macos")]
            automation_permission: Some(false),
            ha_feedback: String::new(),
        };
        let pages = [
            ("onboarding_welcome", Page::Welcome, Action::EditHa),
            (
                "onboarding_presets",
                Page::SetupExposure { custom: false },
                Action::ApplyPreset(ExposurePreset::Recommended),
            ),
            (
                "settings_connections",
                Page::Network,
                Action::Navigate(Page::Network),
            ),
            (
                "settings_entities",
                Page::Exposure { presets: false },
                Action::Navigate(Page::Exposure { presets: false }),
            ),
            (
                "settings_commands",
                Page::Commands,
                Action::Navigate(Page::Commands),
            ),
            (
                "settings_shortcuts",
                Page::Shortcuts,
                Action::Navigate(Page::Shortcuts),
            ),
            (
                "settings_privacy",
                Page::Microphone,
                Action::Navigate(Page::Microphone),
            ),
            ("settings_tray", Page::Tray, Action::Navigate(Page::Tray)),
            (
                "settings_permissions",
                Page::Permissions,
                Action::Navigate(Page::Permissions),
            ),
            (
                "settings_notifications",
                Page::Notifications,
                Action::Navigate(Page::Permissions),
            ),
        ];
        let snap_dir = std::env::var_os("HEXA_SNAPSHOT_DIR").map(std::path::PathBuf::from);
        for (name, page, focus) in pages {
            let height = view.height(page);
            let buttons = buttons_for(&view, page, height);
            for button in &buttons {
                assert!(
                    button.bounds[0] + button.bounds[2] <= RIGHT,
                    "button '{}' overflows right edge on {}",
                    button.label,
                    name
                );
            }
            let mut canvas = Canvas::new(W, height, palette::BACKGROUND);
            paint(
                &mut canvas,
                PaintInput {
                    view: &view,
                    page,
                    height,
                    buttons: &buttons,
                    current_focus: focus,
                    hovered: None,
                    pressed: None,
                    feedback_text: "",
                    physical_w: W * 2,
                    physical_h: height * 2,
                },
            );
            super::super::dialog_canvas::write_snapshot_png(
                &canvas,
                (W * 2, height * 2),
                snap_dir.as_deref(),
                name,
            );
        }

        // Render dark mode snapshots for Commands, Shortcuts, and Permissions.
        let dark_view = View {
            dark_mode: true,
            ..view
        };
        for (name, page) in [
            ("settings_commands_dark", Page::Commands),
            ("settings_shortcuts_dark", Page::Shortcuts),
            ("settings_permissions_dark", Page::Permissions),
        ] {
            let height = dark_view.height(page);
            let buttons = buttons_for(&dark_view, page, height);
            let mut canvas = Canvas::new(
                W,
                height,
                super::super::dialog_canvas::Palette::DARK.background,
            );
            canvas.set_palette(super::super::dialog_canvas::Palette::DARK);
            paint(
                &mut canvas,
                PaintInput {
                    view: &dark_view,
                    page,
                    height,
                    buttons: &buttons,
                    current_focus: Action::Navigate(page),
                    hovered: None,
                    pressed: None,
                    feedback_text: "",
                    physical_w: W * 2,
                    physical_h: height * 2,
                },
            );
            super::super::dialog_canvas::write_snapshot_png(
                &canvas,
                (W * 2, height * 2),
                snap_dir.as_deref(),
                name,
            );
        }

        // Also verify mixed-tone status badges (Accent / Warning / Error / Muted) fit without colliding.
        let mixed = View {
            status: Some(Status {
                mic: MicState::Muted,
                mqtt: MqttStatus::Connecting,
                ha: crate::home_assistant::HaStatus::AuthenticationFailed,
                door_protection: false,
                ..Status::default()
            }),
            door_enabled: false,
            dark_mode: false,
            ..dark_view
        };
        let page = Page::Commands;
        let height = mixed.height(page);
        let buttons = buttons_for(&mixed, page, height);
        let badge_end = LEFT
            + 10
            + mixed
                .status_badges()
                .iter()
                .map(|(k, v, _)| Canvas::status_badge_width(k, v) + 8)
                .sum::<u32>();
        if let Some((label, _)) = mixed.header_action() {
            let action_x = RIGHT - 12 - super::super::dialog_canvas::button_width(label, 24);
            assert!(
                badge_end + 12 < action_x,
                "status badges collide with header action"
            );
        }
        let mut canvas = Canvas::new(W, height, palette::BACKGROUND);
        paint(
            &mut canvas,
            PaintInput {
                view: &mixed,
                page,
                height,
                buttons: &buttons,
                current_focus: Action::Navigate(page),
                hovered: None,
                pressed: None,
                feedback_text: "",
                physical_w: W * 2,
                physical_h: height * 2,
            },
        );
        super::super::dialog_canvas::write_snapshot_png(
            &canvas,
            (W * 2, height * 2),
            snap_dir.as_deref(),
            "settings_status_mixed",
        );
    }
}
