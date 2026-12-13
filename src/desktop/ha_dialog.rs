//! Home Assistant connection, shortcut, and door protection editor.
use super::dialog_canvas::{
    BODY_PX, BadgeTone, ButtonKind, Canvas, CaretBlink, ControlState, MessageTone, SMALL_PX,
    TOGGLE_W, TextEdit, ThemeMode, column_at_px, fit_text_px, hit_test, logical_cursor,
    measure_text, measure_text_f32, palette,
};
use crate::{
    home_assistant::{Action as HaAction, Entity, Settings},
    shortcut_config::HaBinding,
};
use anyhow::{Result, anyhow};
use std::{num::NonZeroU32, rc::Rc, time::Instant};
use tao::{
    dpi::LogicalSize,
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::EventLoopWindowTarget,
    keyboard::{KeyCode, ModifiersState},
    window::{CursorIcon, Window},
};

const W: u32 = 712;
const H: u32 = 562;
const CONNECTION_HEIGHT: u32 = 368;
const SERVER_FIELD_TOP: u32 = 75;
const TOKEN_FIELD_TOP: u32 = 173;
const ROW_HEIGHT: u32 = 46;
const ROW_STEP: u32 = 52;
const SHORTCUT_PICKER_HEIGHT: u32 = 636;
const FIELD_COLUMNS: usize = 81;
const PAGE_SIZE: usize = 6;
const DOMAINS: &[(&str, &str)] = &[
    ("All", ""),
    ("Binary sensors", "binary_sensor"),
    ("Sensors", "sensor"),
    ("Lights", "light"),
    ("Buttons", "button"),
    ("Switches", "switch"),
    ("Automations", "automation"),
    ("Scenes", "scene"),
    ("Scripts", "script"),
    ("Helpers", "input_boolean"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Connection,
    Shortcuts,
    Protection,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Connection => "Home Assistant connection",
            Self::Shortcuts => "Home Assistant shortcuts",
            Self::Protection => "Door privacy",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Picker {
    Shortcut,
    Door,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Url,
    Token,
    Search,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Field(Field),
    ToggleToken,
    Test,
    BrowseSensors,
    Save,
    Close,
    Domain(usize),
    Entity(usize),
    Shortcut(usize),
    Previous,
    Next,
    Bind(HaAction),
    Add,
    Edit,
    ChangeAction,
    ToggleNotify,
    Remove,
    Door,
}

pub(super) enum Choice {
    Close,
    Test(u64, Settings),
    Save(Settings, Page),
    Record {
        index: Option<usize>,
        binding: HaBinding,
    },
    Update {
        index: usize,
        binding: HaBinding,
    },
    Remove(usize),
}

struct Button {
    bounds: [u32; 4],
    label: String,
    control: Control,
    disabled: bool,
}

pub(super) struct Dialog {
    pub window: Rc<Window>,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    canvas: Canvas,
    canvas_height: u32,
    settings: Settings,
    saved: Settings,
    entities: Vec<Entity>,
    bindings: Vec<HaBinding>,
    shortcuts_available: bool,
    busy: bool,
    tested: bool,
    request: u64,
    page: Page,
    picker: Option<Picker>,
    domain: usize,
    offset: usize,
    entity: Option<usize>,
    binding: Option<usize>,
    confirm_remove: Option<usize>,
    edit_action: Option<usize>,
    picker_notify: bool,
    show_token: bool,
    search: String,
    focus: Control,
    hovered: Option<Control>,
    pressed: Option<Control>,
    hit_boxes: Vec<([u32; 4], Control)>,
    cursor: (f64, f64),
    modifiers: ModifiersState,
    editor: TextEdit,
    message: String,
    message_tone: MessageTone,
    window_focused: bool,
    blink: CaretBlink,
    theme_mode: ThemeMode,
    direct_picker: Option<Option<usize>>,
}

impl Dialog {
    pub fn new<T: 'static>(
        target: &EventLoopWindowTarget<T>,
        settings: Settings,
        bindings: Vec<HaBinding>,
        shortcuts_available: bool,
        page: Page,
        theme_mode: ThemeMode,
    ) -> Result<Self> {
        Self::build(
            target,
            settings,
            bindings,
            shortcuts_available,
            page,
            theme_mode,
            None,
        )
    }

    pub fn new_shortcut_picker<T: 'static>(
        target: &EventLoopWindowTarget<T>,
        settings: Settings,
        bindings: Vec<HaBinding>,
        shortcuts_available: bool,
        edit_action: Option<usize>,
        theme_mode: ThemeMode,
    ) -> Result<Self> {
        Self::build(
            target,
            settings,
            bindings,
            shortcuts_available,
            Page::Shortcuts,
            theme_mode,
            Some(edit_action),
        )
    }

    fn build<T: 'static>(
        target: &EventLoopWindowTarget<T>,
        settings: Settings,
        bindings: Vec<HaBinding>,
        shortcuts_available: bool,
        page: Page,
        theme_mode: ThemeMode,
        direct_picker: Option<Option<usize>>,
    ) -> Result<Self> {
        let title = match direct_picker {
            Some(Some(_)) => "Change shortcut action",
            Some(None) => "Add Home Assistant shortcut",
            None => page.title(),
        };
        let builder = super::dialog_canvas::dialog_window(title, W, H, theme_mode);
        let window = Rc::new(builder.build(target)?);
        super::dialog_canvas::center_window(&window);
        let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow!("{e}"))?;
        let surface =
            softbuffer::Surface::new(&context, window.clone()).map_err(|e| anyhow!("{e}"))?;
        let mut canvas = Canvas::new(W, H, palette::BACKGROUND);
        canvas.set_theme(theme_mode.resolve(window.theme()));
        let editor = TextEdit::at_end(&settings.url);
        let dialog = Self {
            window,
            surface,
            canvas,
            canvas_height: H,
            saved: settings.clone(),
            settings,
            entities: Vec::new(),
            bindings,
            shortcuts_available,
            busy: false,
            tested: false,
            request: 0,
            page,
            picker: None,
            domain: 0,
            offset: 0,
            entity: None,
            binding: direct_picker.flatten(),
            confirm_remove: None,
            edit_action: direct_picker.flatten(),
            picker_notify: false,
            show_token: false,
            search: String::new(),
            focus: if page == Page::Connection {
                Control::Field(Field::Url)
            } else {
                Control::Close
            },
            hovered: None,
            pressed: None,
            hit_boxes: Vec::with_capacity(32),
            cursor: (0.0, 0.0),
            modifiers: ModifiersState::empty(),
            editor,
            message: String::new(),
            message_tone: MessageTone::Muted,
            window_focused: true,
            blink: CaretBlink::default(),
            theme_mode,
            direct_picker,
        };
        dialog.window.set_always_on_top(true);
        dialog.show();
        Ok(dialog)
    }

    pub fn is_direct_picker(&self) -> bool {
        self.direct_picker.is_some()
    }

    pub fn show(&self) {
        super::dialog_canvas::focus_window(&self.window);
    }

    pub(super) fn caret_deadline(&mut self, now: Instant) -> Option<Instant> {
        let editing = self.window_focused && !self.busy && matches!(self.focus, Control::Field(_));
        let (deadline, redraw) = self.blink.advance(editing, now);
        if redraw {
            self.window.request_redraw();
        }
        deadline
    }

    pub fn message(&mut self, message: impl Into<String>) {
        self.show_message(message, MessageTone::Muted);
    }

    pub fn error(&mut self, message: impl Into<String>) {
        self.show_message(message, MessageTone::Error);
    }

    fn show_message(&mut self, message: impl Into<String>, tone: MessageTone) {
        self.message = message.into();
        self.message_tone = tone;
        self.window.request_redraw();
    }

    pub fn saved(&mut self, settings: Settings) {
        let connection_changed = !self.connection_saved();
        self.saved = settings.clone();
        self.settings = settings;
        if let Control::Field(field) = self.focus {
            self.editor = TextEdit::at_end(self.field_value(field));
        }
        self.picker = None;
        self.sync_layout();
        if connection_changed && self.tested {
            self.show_message("Connection saved.", MessageTone::Success);
        } else {
            self.message("Saved.");
        }
    }

    pub fn refresh_bindings(&mut self, bindings: &[HaBinding]) {
        self.bindings = bindings.to_vec();
        self.binding = self.binding.filter(|&index| index < bindings.len());
        self.confirm_remove = None;
        self.offset = 0;
        self.edit_action = None;
        self.change_page(Page::Shortcuts);
        self.message("Shortcuts saved.");
    }

    pub fn begin_test(&mut self) -> Option<Choice> {
        if self.busy || self.settings.url.trim().is_empty() || self.settings.token.trim().is_empty()
        {
            return None;
        }
        if self.settings.url.trim() != self.settings.url
            || self.settings.token.trim() != self.settings.token
        {
            self.settings.url = self.settings.url.trim().into();
            self.settings.token = self.settings.token.trim().into();
            if let Control::Field(field) = self.focus {
                self.editor = TextEdit::at_end(self.field_value(field));
            }
        }
        self.request = self.request.wrapping_add(1);
        self.busy = true;
        self.tested = false;
        self.show_message("Connecting to Home Assistant...", MessageTone::Success);
        Some(Choice::Test(self.request, self.settings.clone()))
    }

    pub fn test_result(
        &mut self,
        request: u64,
        result: Result<Vec<Entity>, String>,
    ) -> Option<bool> {
        if self.request != request {
            return None;
        }
        self.busy = false;
        let saved_check = self.connection_saved().then_some(result.is_ok());
        match result {
            Ok(mut entities) => {
                self.entity = None;
                entities.retain(|entity| DOMAINS[1..].iter().any(|(_, d)| *d == entity.domain()));
                entities.sort_by(|a, b| {
                    a.domain()
                        .cmp(b.domain())
                        .then_with(|| a.name().to_lowercase().cmp(&b.name().to_lowercase()))
                        .then_with(|| a.entity_id.cmp(&b.entity_id))
                });
                self.entities = entities;
                self.tested = true;
                if self.connection_saved() && matches!(self.page, Page::Protection) {
                    let _ = self.activate(Control::BrowseSensors);
                } else if self.connection_saved()
                    && let Some(edit_action) = self.direct_picker
                {
                    let control = if let Some(index) = edit_action {
                        self.binding = Some(index);
                        Control::ChangeAction
                    } else {
                        Control::Add
                    };
                    let _ = self.activate(control);
                } else if self.connection_saved() {
                    self.show_message("Connected to Home Assistant.", MessageTone::Success);
                } else {
                    self.show_message(
                        "Connected. Save the connection to use Home Assistant features.",
                        MessageTone::Success,
                    );
                }
            }
            Err(error) => self.error(error),
        }
        saved_check
    }

    fn connection_saved(&self) -> bool {
        self.settings.url == self.saved.url && self.settings.token == self.saved.token
    }

    fn change_page(&mut self, page: Page) {
        self.picker = None;
        self.confirm_remove = None;
        self.page = page;
        self.offset = 0;
        self.focus = if page == Page::Connection {
            self.editor = TextEdit::at_end(&self.settings.url);
            Control::Field(Field::Url)
        } else {
            Control::Close
        };
        self.blink.reset();
        self.sync_layout();
    }

    fn layout(&self) -> Layout<'_> {
        Layout {
            settings: &self.settings,
            saved: &self.saved,
            entities: &self.entities,
            bindings: &self.bindings,
            shortcuts_available: self.shortcuts_available,
            busy: self.busy,
            tested: self.tested,
            page: self.page,
            picker: self.picker,
            domain: self.domain,
            offset: self.offset,
            entity: self.entity,
            binding: self.binding,
            confirm_remove: self.confirm_remove,
            picker_notify: self.picker_notify,
            show_token: self.show_token,
            search: &self.search,
            focus: self.focus,
            hovered: self.hovered,
            pressed: self.pressed,
            message: &self.message,
            message_tone: self.message_tone,
        }
    }

    fn layout_height(&self) -> u32 {
        self.layout().height()
    }

    fn sync_layout(&mut self) {
        let height = self.layout_height();
        if height != self.canvas_height {
            self.window.set_inner_size(LogicalSize::new(W, height));
            let pal = self.canvas.palette();
            self.canvas = Canvas::new(W, height, pal.background);
            self.canvas.set_palette(pal);
            self.canvas_height = height;
        }
    }

    fn buttons(&self) -> Vec<Button> {
        self.layout().buttons()
    }

    fn activate(&mut self, control: Control) -> Option<Choice> {
        self.focus = control;
        if control != Control::Remove {
            self.confirm_remove = None;
        }
        self.blink.reset();
        self.window.request_redraw();
        match control {
            Control::BrowseSensors => {
                let domain = "binary_sensor";
                self.domain = DOMAINS
                    .iter()
                    .position(|(_, name)| *name == domain)
                    .unwrap_or(0);
                self.search.clear();
                self.entity = None;
                self.offset = 0;
                self.picker = Some(Picker::Door);
                self.sync_layout();
                self.message("Select a binary sensor to use for door protection.");
            }
            Control::Field(_) => {}
            Control::ToggleToken => {
                self.show_token = !self.show_token;
            }
            Control::Test => {
                let choice = self.begin_test();
                if choice.is_none() && !self.busy {
                    self.error("Enter the Home Assistant address and access token.");
                }
                return choice;
            }
            Control::Save => return Some(Choice::Save(self.settings.clone(), Page::Connection)),
            Control::Close => {
                if self.picker.is_some() && self.direct_picker.is_none() {
                    self.picker = None;
                    self.entity = None;
                    self.edit_action = None;
                    self.search.clear();
                    self.offset = 0;
                    self.focus = Control::Close;
                    self.sync_layout();
                } else {
                    return Some(Choice::Close);
                }
            }
            Control::Domain(index) => {
                self.domain = index;
                self.offset = 0;
                self.entity = None;
            }
            Control::Entity(index) => self.entity = Some(index),
            Control::Shortcut(index) => self.binding = Some(index),
            Control::Previous => self.offset = self.offset.saturating_sub(PAGE_SIZE),
            Control::Next => self.offset += PAGE_SIZE,
            Control::Add | Control::ChangeAction => {
                self.edit_action = if control == Control::Add {
                    None
                } else {
                    Some(self.binding?)
                };
                self.picker_notify = self
                    .edit_action
                    .and_then(|index| self.bindings.get(index))
                    .is_some_and(|binding| binding.notify);
                self.picker = Some(Picker::Shortcut);
                self.domain = 0;
                self.search.clear();
                self.entity = None;
                self.offset = 0;
                self.sync_layout();
                self.message("Select an entity, then its shortcut action.");
            }
            Control::ToggleNotify => {
                if self.picker == Some(Picker::Shortcut) {
                    self.picker_notify = !self.picker_notify;
                } else {
                    let index = self.binding?;
                    let mut binding = self.bindings.get(index)?.clone();
                    binding.notify = !binding.notify;
                    return Some(Choice::Update { index, binding });
                }
            }
            Control::Bind(action) => {
                let entity_id = self.entities.get(self.entity?)?.entity_id.clone();
                return bind_choice(
                    &self.bindings,
                    self.edit_action,
                    entity_id,
                    action,
                    self.picker_notify,
                );
            }
            Control::Edit => {
                let index = self.binding?;
                return Some(Choice::Record {
                    index: Some(index),
                    binding: self.bindings.get(index)?.clone(),
                });
            }
            Control::Remove => {
                let index = self.binding?;
                if self.confirm_remove == Some(index) {
                    self.confirm_remove = None;
                    return Some(Choice::Remove(index));
                }
                self.confirm_remove = Some(index);
                let chord = self
                    .bindings
                    .get(index)
                    .map_or("this shortcut", |b| b.chord.as_str());
                self.error(format!("Click Confirm remove again to delete '{chord}'."));
                return None;
            }
            Control::Door => {
                let mut settings = self.saved.clone();
                settings.door = Some(self.entities.get(self.entity?)?.entity_id.clone());
                settings.enabled = Some(true);
                return Some(Choice::Save(settings, Page::Protection));
            }
        }
        None
    }

    fn field_value(&self, field: Field) -> &str {
        match field {
            Field::Url => &self.settings.url,
            Field::Token => &self.settings.token,
            Field::Search => &self.search,
        }
    }

    fn field_changed(&mut self, field: Field) {
        if field == Field::Search {
            self.offset = 0;
            self.entity = None;
        } else {
            self.request = self.request.wrapping_add(1);
            self.busy = false;
            self.tested = false;
            self.entity = None;
            self.entities.clear();
            self.message.clear();
        }
    }

    fn hit_control(&self) -> Option<(Control, [u32; 4])> {
        let (x, y) = logical_cursor(self.cursor, self.window.inner_size(), W, self.canvas_height);
        self.hit_boxes
            .iter()
            .find(|(bounds, _)| hit_test(*bounds, x, y))
            .map(|(bounds, control)| (*control, *bounds))
    }

    fn place_cursor_in_field(&mut self, field: Field, bounds: [u32; 4]) {
        let (x, _) = logical_cursor(
            self.cursor,
            self.window.inner_size(),
            W,
            self.layout_height(),
        );
        if self.focus != Control::Field(field) {
            self.editor = TextEdit::at_end(self.field_value(field));
        }
        let raw = self.field_value(field).to_owned();
        let masked = field == Field::Token && !self.show_token;
        let (visible, _) = self.editor.visible(&raw, FIELD_COLUMNS, masked);
        let column = column_at_px(&visible, (x - f64::from(bounds[0]) - 10.0) as f32, BODY_PX);
        self.editor
            .place(raw.chars().count(), column, FIELD_COLUMNS);
    }

    pub fn input(&mut self, event: WindowEvent<'_>) -> Option<Choice> {
        match event {
            WindowEvent::CloseRequested => return Some(Choice::Close),
            WindowEvent::ThemeChanged(theme) => {
                self.canvas.set_theme(self.theme_mode.resolve(theme));
                self.window.request_redraw();
            }
            WindowEvent::Focused(focused) => {
                self.window_focused = focused;
                self.modifiers = ModifiersState::empty();
                self.pressed = None;
                self.blink.reset();
                self.window.request_redraw();
            }
            WindowEvent::ModifiersChanged(value) => self.modifiers = value,
            WindowEvent::CursorLeft { .. } => {
                if self.hovered.take().is_some() || self.pressed.take().is_some() {
                    self.window.set_cursor_icon(CursorIcon::Default);
                    self.window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x, position.y);
                let next = self.hit_control().map(|(c, _)| c);
                if next != self.hovered {
                    self.hovered = next;
                    self.window.set_cursor_icon(match next {
                        Some(Control::Field(_)) => CursorIcon::Text,
                        Some(_) => CursorIcon::Hand,
                        None => CursorIcon::Default,
                    });
                    self.window.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                self.pressed = self.hit_control().map(|(c, _)| c);
                if self.pressed.is_some() {
                    self.window.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                let was_pressed = self.pressed.take();
                if let Some((control, bounds)) = self.hit_control() {
                    if let Control::Field(field) = control {
                        self.place_cursor_in_field(field, bounds);
                    }
                    return self.activate(control);
                } else if was_pressed.is_some() {
                    self.window.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Right,
                ..
            } => {
                if !self.busy
                    && let Some((Control::Field(field), bounds)) = self.hit_control()
                {
                    self.place_cursor_in_field(field, bounds);
                    self.focus = Control::Field(field);
                    let value = match field {
                        Field::Url => &mut self.settings.url,
                        Field::Token => &mut self.settings.token,
                        Field::Search => &mut self.search,
                    };
                    match self.editor.paste(value, 8192) {
                        Ok(true) => self.field_changed(field),
                        Ok(false) => {}
                        Err(message) => self.error(message),
                    }
                    self.blink.reset();
                    self.window.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let code = event.physical_key;
                if code == KeyCode::Escape {
                    if self.confirm_remove.take().is_some() {
                        self.message.clear();
                        self.window.request_redraw();
                        return None;
                    }
                    return self.activate(Control::Close);
                }
                if code == KeyCode::Tab {
                    self.confirm_remove = None;
                    let buttons: Vec<_> =
                        self.buttons().into_iter().filter(|b| !b.disabled).collect();
                    if buttons.is_empty() {
                        return None;
                    }
                    let focused = buttons
                        .iter()
                        .position(|button| button.control == self.focus);
                    let index = match (focused, self.modifiers.shift_key()) {
                        (Some(i), false) => (i + 1) % buttons.len(),
                        (Some(i), true) => (i + buttons.len() - 1) % buttons.len(),
                        (None, false) => 0,
                        (None, true) => buttons.len() - 1,
                    };
                    self.focus = buttons[index].control;
                    if let Control::Field(field) = self.focus {
                        self.editor = TextEdit::at_end(self.field_value(field));
                    }
                    self.blink.reset();
                    self.window.request_redraw();
                } else if let Control::Field(field) = self.focus {
                    if matches!(code, KeyCode::Enter | KeyCode::NumpadEnter)
                        && field != Field::Search
                    {
                        return self.activate(Control::Test);
                    }
                    let masked = field == Field::Token && !self.show_token;
                    let value = match field {
                        Field::Url => &mut self.settings.url,
                        Field::Token => &mut self.settings.token,
                        Field::Search => &mut self.search,
                    };
                    match self.editor.key(value, &event, self.modifiers, 8192, masked) {
                        Ok(true) => self.field_changed(field),
                        Ok(false) => {}
                        Err(message) => self.error(message),
                    }
                    self.blink.reset();
                    self.window.request_redraw();
                } else if matches!(code, KeyCode::Enter | KeyCode::NumpadEnter | KeyCode::Space)
                    && !event.repeat
                    && self
                        .buttons()
                        .iter()
                        .any(|b| !b.disabled && b.control == self.focus)
                {
                    return self.activate(self.focus);
                }
            }
            _ => (),
        }
        None
    }

    pub fn draw(&mut self) -> Result<()> {
        self.sync_layout();
        let size = self.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        let layout = Layout {
            settings: &self.settings,
            saved: &self.saved,
            entities: &self.entities,
            bindings: &self.bindings,
            shortcuts_available: self.shortcuts_available,
            busy: self.busy,
            tested: self.tested,
            page: self.page,
            picker: self.picker,
            domain: self.domain,
            offset: self.offset,
            entity: self.entity,
            binding: self.binding,
            confirm_remove: self.confirm_remove,
            picker_notify: self.picker_notify,
            show_token: self.show_token,
            search: &self.search,
            focus: self.focus,
            hovered: self.hovered,
            pressed: self.pressed,
            message: &self.message,
            message_tone: self.message_tone,
        };
        let buttons = layout.buttons();
        self.hit_boxes.clear();
        self.hit_boxes.extend(
            buttons
                .iter()
                .filter(|b| !b.disabled)
                .map(|b| (b.bounds, b.control)),
        );
        self.surface.resize(w, h).map_err(|e| anyhow!("{e}"))?;
        let mut buffer = self.surface.buffer_mut().map_err(|e| anyhow!("{e}"))?;
        layout.paint_buttons(
            &buttons,
            &mut self.canvas,
            &mut self.editor,
            self.window_focused,
            self.blink.visible(),
            w.get(),
            h.get(),
        );
        self.canvas.copy_scaled_to(&mut buffer, w.get(), h.get());
        self.canvas.release_pixels();
        buffer.present().map_err(|e| anyhow!("{e}"))?;
        Ok(())
    }
}

struct Layout<'a> {
    settings: &'a Settings,
    saved: &'a Settings,
    entities: &'a [Entity],
    bindings: &'a [HaBinding],
    shortcuts_available: bool,
    busy: bool,
    tested: bool,
    page: Page,
    picker: Option<Picker>,
    domain: usize,
    offset: usize,
    entity: Option<usize>,
    binding: Option<usize>,
    confirm_remove: Option<usize>,
    picker_notify: bool,
    show_token: bool,
    search: &'a str,
    focus: Control,
    hovered: Option<Control>,
    pressed: Option<Control>,
    message: &'a str,
    message_tone: MessageTone,
}

fn entity_state_tone(state: &str) -> BadgeTone {
    match state.to_ascii_lowercase().as_str() {
        "on" | "home" | "open" | "playing" | "unlocked" | "active" => BadgeTone::Success,
        "off" | "closed" | "idle" | "standby" | "paused" | "not_home" => BadgeTone::Muted,
        "unavailable" | "unknown" | "error" => BadgeTone::Warning,
        _ => BadgeTone::Accent,
    }
}

impl Layout<'_> {
    fn connection_saved(&self) -> bool {
        self.settings.url == self.saved.url && self.settings.token == self.saved.token
    }

    fn height(&self) -> u32 {
        match (self.page, self.picker) {
            (Page::Connection, _) => CONNECTION_HEIGHT,
            (Page::Protection, Some(Picker::Door)) => {
                let rows = self
                    .entities
                    .iter()
                    .filter(|entry| entry.domain() == "binary_sensor")
                    .count();
                let padding = if rows > PAGE_SIZE { 256 } else { 220 };
                padding + ROW_STEP * rows.clamp(1, PAGE_SIZE) as u32
            }
            (Page::Protection, None) => 338,
            (Page::Shortcuts, Some(Picker::Shortcut)) => SHORTCUT_PICKER_HEIGHT,
            (Page::Shortcuts, None) if self.bindings.is_empty() => 274,
            _ => H,
        }
    }

    fn results_for(&self, domain: &str) -> Vec<usize> {
        let query = self.search.trim().to_lowercase();
        self.entities
            .iter()
            .enumerate()
            .filter(|(_, entity)| {
                (domain.is_empty() || entity.domain() == domain)
                    && (query.is_empty()
                        || entity.entity_id.to_lowercase().contains(&query)
                        || entity.name().to_lowercase().contains(&query))
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn add_entity_picker(&self, add: &mut impl FnMut(Control, &str, [u32; 4], bool), domain: &str) {
        let compact = self.picker == Some(Picker::Door);
        let search_y = 70;
        let rows_y = if compact { 114 } else { 180 };
        add(
            Control::Field(Field::Search),
            "",
            [20, search_y, 670, 30],
            false,
        );
        if domain.is_empty() {
            for (index, (label, _)) in DOMAINS.iter().enumerate() {
                add(
                    Control::Domain(index),
                    label,
                    [
                        20 + index as u32 % 5 * 136,
                        110 + index as u32 / 5 * 32,
                        126,
                        26,
                    ],
                    false,
                );
            }
        }
        let domain = if domain.is_empty() {
            DOMAINS[self.domain].1
        } else {
            domain
        };
        let results = self.results_for(domain);
        for (row, &index) in results.iter().skip(self.offset).take(PAGE_SIZE).enumerate() {
            add(
                Control::Entity(index),
                "",
                [20, rows_y + row as u32 * ROW_STEP, 670, ROW_HEIGHT],
                false,
            );
        }
        if results.len() > PAGE_SIZE {
            let page_y = if compact { self.height() - 134 } else { 498 };
            add(
                Control::Previous,
                "Previous",
                [20, page_y, 84, 28],
                self.offset == 0,
            );
            add(
                Control::Next,
                "Next",
                [196, page_y, 72, 28],
                self.offset + PAGE_SIZE >= results.len(),
            );
        }
    }

    fn buttons(&self) -> Vec<Button> {
        let mut buttons = Vec::new();
        let mut add = |control, label: &str, bounds, disabled| {
            buttons.push(Button {
                bounds,
                label: label.into(),
                control,
                disabled,
            });
        };
        match self.page {
            Page::Connection => {
                add(
                    Control::Field(Field::Url),
                    "",
                    [20, SERVER_FIELD_TOP, 670, 30],
                    false,
                );
                add(
                    Control::Field(Field::Token),
                    "",
                    [20, TOKEN_FIELD_TOP, 594, 30],
                    false,
                );
                add(
                    Control::ToggleToken,
                    if self.show_token { "Hide" } else { "Show" },
                    [622, TOKEN_FIELD_TOP, 68, 30],
                    false,
                );
                if !self.busy {
                    add(Control::Test, "Test connection", [20, 236, 151, 32], false);
                }
                if self.tested && !self.connection_saved() {
                    add(Control::Save, "Save connection", [181, 236, 151, 32], false);
                }
            }
            Page::Protection => {
                let connected = self.tested && self.connection_saved();
                if self.picker == Some(Picker::Door) {
                    self.add_entity_picker(&mut add, "binary_sensor");
                    if self
                        .entity
                        .and_then(|index| self.entities.get(index))
                        .is_some()
                    {
                        add(
                            Control::Door,
                            "Use this door",
                            [514, self.height() - 94, 176, 32],
                            false,
                        );
                    }
                } else if connected {
                    add(
                        Control::BrowseSensors,
                        "Choose sensor",
                        [20, 215, 148, 32],
                        false,
                    );
                }
            }
            Page::Shortcuts => {
                if self.picker == Some(Picker::Shortcut) {
                    self.add_entity_picker(&mut add, "");
                    if self.shortcuts_available {
                        add(
                            Control::ToggleNotify,
                            "Notify on run",
                            [690 - TOGGLE_W, 498, TOGGLE_W, 28],
                            false,
                        );
                    }
                    if let Some(entity) = self.entity.and_then(|index| self.entities.get(index))
                        && self.shortcuts_available
                    {
                        for (index, &action) in
                            HaAction::for_domain(entity.domain()).iter().enumerate()
                        {
                            add(
                                Control::Bind(action),
                                action.label(),
                                [20 + index as u32 * 145, 538, 136, 30],
                                false,
                            );
                        }
                    }
                } else {
                    for (row, index) in (self.offset..self.bindings.len())
                        .take(PAGE_SIZE)
                        .enumerate()
                    {
                        add(
                            Control::Shortcut(index),
                            "",
                            [20, 82 + row as u32 * ROW_STEP, 670, ROW_HEIGHT],
                            false,
                        );
                    }
                    if self.bindings.len() > PAGE_SIZE {
                        add(
                            Control::Previous,
                            "Previous",
                            [20, 400, 84, 28],
                            self.offset == 0,
                        );
                        add(
                            Control::Next,
                            "Next",
                            [196, 400, 72, 28],
                            self.offset + PAGE_SIZE >= self.bindings.len(),
                        );
                    }
                    let toolbar_y = if self.bindings.is_empty() {
                        self.height() - 102
                    } else {
                        456
                    };
                    if self.shortcuts_available {
                        if self.tested && self.connection_saved() {
                            add(
                                Control::Add,
                                "Add shortcut",
                                [20, toolbar_y, 122, 32],
                                false,
                            );
                        }
                        if self.binding.is_some() {
                            add(
                                Control::Edit,
                                "Change keys",
                                [150, toolbar_y, 114, 32],
                                false,
                            );
                            if self.tested && self.connection_saved() {
                                add(
                                    Control::ChangeAction,
                                    "Change action",
                                    [272, toolbar_y, 124, 32],
                                    false,
                                );
                            }
                        }
                    }
                    if self
                        .binding
                        .and_then(|index| self.bindings.get(index))
                        .is_some()
                    {
                        let confirming =
                            self.confirm_remove.is_some() && self.confirm_remove == self.binding;
                        let (remove_label, remove_w) = if confirming {
                            ("Confirm remove", 136)
                        } else {
                            ("Remove", 92)
                        };
                        let toggle_x = 690 - remove_w - 22 - TOGGLE_W;
                        add(
                            Control::ToggleNotify,
                            "Notify",
                            [toggle_x, toolbar_y, TOGGLE_W, 32],
                            false,
                        );
                        add(
                            Control::Remove,
                            remove_label,
                            [690 - remove_w, toolbar_y, remove_w, 32],
                            false,
                        );
                    }
                }
            }
        }
        add(
            Control::Close,
            if self.picker.is_some() {
                "Back"
            } else {
                "Close"
            },
            [594, self.height() - 44, 96, 32],
            false,
        );
        buttons
    }

    #[cfg(test)]
    fn paint(
        &self,
        canvas: &mut Canvas,
        active_editor: &mut TextEdit,
        window_focused: bool,
        caret_visible: bool,
        physical_w: u32,
        physical_h: u32,
    ) {
        let buttons = self.buttons();
        self.paint_buttons(
            &buttons,
            canvas,
            active_editor,
            window_focused,
            caret_visible,
            physical_w,
            physical_h,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_buttons(
        &self,
        buttons: &[Button],
        canvas: &mut Canvas,
        active_editor: &mut TextEdit,
        window_focused: bool,
        caret_visible: bool,
        physical_w: u32,
        physical_h: u32,
    ) {
        let pal = canvas.palette();
        let logical_height = self.height();
        let connected = self.tested && self.connection_saved();
        let entities_visible = buttons
            .iter()
            .any(|button| matches!(button.control, Control::Entity(_)));
        canvas.resize_surface(W, logical_height, physical_w, physical_h);
        canvas.clear_background();
        canvas.text(20, 16, self.page.title(), 2, pal.ink);
        match self.page {
            Page::Connection => {
                canvas.text_bold(
                    20,
                    SERVER_FIELD_TOP - 20,
                    "Server address",
                    BODY_PX,
                    pal.ink,
                );
                canvas.text_sized(
                    20,
                    112,
                    "For local Home Assistant, use port 8123 (e.g. homeassistant.local:8123).",
                    SMALL_PX,
                    false,
                    pal.muted,
                );
                #[cfg(target_os = "macos")]
                canvas.text_sized(
                    20,
                    130,
                    "Allow local network access if macOS asks.",
                    SMALL_PX,
                    false,
                    pal.muted,
                );
                canvas.text_bold(
                    20,
                    TOKEN_FIELD_TOP - 20,
                    "Long-lived access token",
                    BODY_PX,
                    pal.ink,
                );
                canvas.text_sized(
                    20,
                    211,
                    "Create a long-lived access token in your Home Assistant profile.",
                    SMALL_PX,
                    false,
                    pal.muted,
                );
            }
            Page::Protection => {
                if self.picker == Some(Picker::Door) {
                    canvas.text_sized(
                        20,
                        46,
                        "Choose a Home Assistant binary sensor.",
                        BODY_PX,
                        false,
                        pal.muted,
                    );
                    if !entities_visible {
                        canvas.text_sized(
                            20,
                            152,
                            "No binary sensors match this search.",
                            BODY_PX,
                            false,
                            pal.muted,
                        );
                    }
                    let count = self.results_for("binary_sensor").len();
                    if count > PAGE_SIZE {
                        let page_num = self.offset / PAGE_SIZE + 1;
                        let total_pages = count.div_ceil(PAGE_SIZE);
                        let label = format!("Page {page_num} / {total_pages}");
                        let label_w = measure_text(&label, SMALL_PX, false);
                        let page_y = logical_height - 128;
                        canvas.text_sized(
                            104 + 92u32.saturating_sub(label_w) / 2,
                            page_y,
                            &label,
                            SMALL_PX,
                            false,
                            pal.muted,
                        );
                    }
                } else {
                    canvas.text_sized(
                        20,
                        106,
                        "Mute your microphones automatically when a door opens.",
                        BODY_PX,
                        false,
                        pal.ink,
                    );
                    canvas.text_sized(
                        20,
                        126,
                        "After the door stays closed for three seconds, HexaAgent restores state.",
                        SMALL_PX,
                        false,
                        pal.muted,
                    );
                    canvas.text_bold(20, 165, "Door sensor", BODY_PX, pal.ink);
                    let label = match (self.saved.enabled == Some(true), &self.saved.door) {
                        (true, Some(door)) => format!("On - {door}"),
                        (false, Some(door)) => format!("Off - {door}"),
                        (_, None) if connected => "Choose a Home Assistant binary sensor.".into(),
                        (_, None) => {
                            "Connect Home Assistant in Settings > Connections to choose a sensor."
                                .into()
                        }
                    };
                    canvas.text_sized(
                        20,
                        186,
                        &fit_text_px(&label, W - 40, BODY_PX, false),
                        BODY_PX,
                        false,
                        pal.muted,
                    );
                }
            }
            Page::Shortcuts => {
                let description = if self.picker == Some(Picker::Shortcut) {
                    "Choose an entity, then choose the action for its shortcut."
                } else if !self.shortcuts_available {
                    "Global shortcuts are unavailable in this desktop session."
                } else if !connected {
                    "Connect Home Assistant in Settings > Connections to choose shortcut targets."
                } else if self.bindings.is_empty() {
                    "Add a shortcut to control an entity from your keyboard."
                } else {
                    "Select a shortcut to edit its keys or action."
                };
                canvas.text_sized(
                    20,
                    if self.picker == Some(Picker::Shortcut) {
                        46
                    } else {
                        50
                    },
                    description,
                    SMALL_PX,
                    false,
                    pal.muted,
                );
                if self.picker == Some(Picker::Shortcut) {
                    let results = self.results_for(DOMAINS[self.domain].1);
                    if results.len() > PAGE_SIZE {
                        let page_num = self.offset / PAGE_SIZE + 1;
                        let total_pages = results.len().div_ceil(PAGE_SIZE);
                        let label = format!("Page {page_num} / {total_pages}");
                        let label_w = measure_text(&label, SMALL_PX, false);
                        canvas.text_sized(
                            104 + 92u32.saturating_sub(label_w) / 2,
                            504,
                            &label,
                            SMALL_PX,
                            false,
                            pal.muted,
                        );
                    }
                    if self.shortcuts_available {
                        let label = "Notify on run";
                        let label_w = measure_text(label, SMALL_PX, false);
                        canvas.text_sized(
                            690 - TOGGLE_W - 10 - label_w,
                            504,
                            label,
                            SMALL_PX,
                            false,
                            pal.muted,
                        );
                    }
                    if !entities_visible {
                        canvas.text_sized(
                            20,
                            194,
                            "No entities match this search.",
                            BODY_PX,
                            false,
                            pal.muted,
                        );
                    } else if self.entity.is_none() {
                        canvas.text_sized(
                            20,
                            545,
                            "Select an entity above to choose its shortcut action.",
                            SMALL_PX,
                            false,
                            pal.muted,
                        );
                    }
                } else {
                    if self.bindings.len() > PAGE_SIZE {
                        let page_num = self.offset / PAGE_SIZE + 1;
                        let total_pages = self.bindings.len().div_ceil(PAGE_SIZE);
                        let label = format!("Page {page_num} / {total_pages}");
                        let label_w = measure_text(&label, SMALL_PX, false);
                        canvas.text_sized(
                            104 + 92u32.saturating_sub(label_w) / 2,
                            406,
                            &label,
                            SMALL_PX,
                            false,
                            pal.muted,
                        );
                    }
                    if self
                        .binding
                        .and_then(|index| self.bindings.get(index))
                        .is_some()
                    {
                        let confirming =
                            self.confirm_remove.is_some() && self.confirm_remove == self.binding;
                        let remove_w = if confirming { 136 } else { 92 };
                        let toggle_x = 690 - remove_w - 22 - TOGGLE_W;
                        let label = "Notify";
                        let label_w = measure_text(label, SMALL_PX, false);
                        canvas.text_sized(
                            toggle_x - 8 - label_w,
                            464,
                            label,
                            SMALL_PX,
                            false,
                            pal.muted,
                        );
                    }
                }
            }
        }
        let footer_y = logical_height - 56;
        canvas.footer_divider(20, W - 20, footer_y);
        for button in buttons {
            let [x, y, width, height] = button.bounds;
            let focused = self.focus == button.control;
            let state = ControlState {
                hovered: self.hovered == Some(button.control),
                pressed: self.pressed == Some(button.control),
                focused,
                disabled: button.disabled,
            };
            match button.control {
                Control::Field(field) => {
                    let raw = match field {
                        Field::Url => self.settings.url.as_str(),
                        Field::Token => self.settings.token.as_str(),
                        Field::Search => self.search,
                    };
                    let masked = field == Field::Token && !self.show_token;
                    let mut inactive = TextEdit::at_end(raw);
                    let editor = if focused {
                        &mut *active_editor
                    } else {
                        &mut inactive
                    };
                    let (text, caret) = editor.visible(raw, FIELD_COLUMNS, masked);
                    canvas.card(
                        [x, y, width, height],
                        6,
                        if focused {
                            pal.focus
                        } else if state.hovered {
                            pal.border_strong
                        } else {
                            pal.border
                        },
                        pal.surface,
                    );
                    let editing = focused && window_focused && !self.busy;
                    if editing && editor.selected {
                        let sel_w =
                            measure_text(&text, BODY_PX, false).min(width.saturating_sub(20));
                        canvas.rect(x + 10, y + 6, sel_w, height - 12, pal.selection);
                    }
                    if field == Field::Search && raw.is_empty() {
                        canvas.text_sized(
                            x + 10,
                            y + 6,
                            "Search by name or entity ID",
                            BODY_PX,
                            false,
                            pal.muted,
                        );
                    } else {
                        canvas.text_sized(x + 10, y + 6, &text, BODY_PX, false, pal.ink);
                    }
                    if editing && !editor.selected && caret_visible {
                        let prefix: String = text.chars().take(caret as usize).collect();
                        let caret_x =
                            x + 10 + measure_text_f32(&prefix, BODY_PX, false).round() as u32;
                        canvas.rect(caret_x.min(x + width - 6), y + 7, 1, height - 14, pal.focus);
                    }
                }
                Control::Entity(index) => {
                    let entity = &self.entities[index];
                    let selected = self.entity == Some(index);
                    canvas.card(
                        [x, y, width, height],
                        6,
                        if focused || selected {
                            pal.focus
                        } else if state.hovered {
                            pal.border_strong
                        } else {
                            pal.border
                        },
                        if selected {
                            pal.accent_bg
                        } else if state.hovered {
                            pal.surface_hover
                        } else {
                            pal.surface
                        },
                    );
                    let pill_w = Canvas::pill_tone_width(&entity.state);
                    let pill_x = x + width - 10 - pill_w;
                    let pill_y = y + (height.saturating_sub(24)) / 2;
                    canvas.pill_tone(
                        pill_x,
                        pill_y,
                        &entity.state,
                        entity_state_tone(&entity.state),
                    );
                    let text_budget = pill_x.saturating_sub(x + 20);
                    let title = fit_text_px(entity.name(), text_budget, BODY_PX, true);
                    let sub = fit_text_px(&entity.entity_id, text_budget, SMALL_PX, false);
                    canvas.text_bold(x + 10, y + 5, &title, BODY_PX, pal.ink);
                    canvas.text_sized(x + 10, y + 25, &sub, SMALL_PX, false, pal.muted);
                }
                Control::Shortcut(index) => {
                    let binding = &self.bindings[index];
                    let selected = self.binding == Some(index);
                    canvas.card(
                        [x, y, width, height],
                        6,
                        if focused || selected {
                            pal.focus
                        } else if state.hovered {
                            pal.border_strong
                        } else {
                            pal.border
                        },
                        if selected {
                            pal.accent_bg
                        } else if state.hovered {
                            pal.surface_hover
                        } else {
                            pal.surface
                        },
                    );
                    let mut right_edge = x + width - 10;
                    if binding.notify {
                        let nw = Canvas::pill_tone_width("Notify");
                        right_edge = right_edge.saturating_sub(nw);
                        canvas.pill_tone(
                            right_edge,
                            y + (height.saturating_sub(24)) / 2,
                            "Notify",
                            BadgeTone::Accent,
                        );
                        right_edge = right_edge.saturating_sub(6);
                    }
                    let act_label = binding.action.label();
                    let aw = Canvas::pill_tone_width(act_label);
                    right_edge = right_edge.saturating_sub(aw);
                    canvas.pill_tone(
                        right_edge,
                        y + (height.saturating_sub(24)) / 2,
                        act_label,
                        BadgeTone::Muted,
                    );
                    let text_budget = right_edge.saturating_sub(x + 20);
                    let title = fit_text_px(&binding.chord, text_budget, BODY_PX, true);
                    let sub = fit_text_px(&binding.entity_id, text_budget, SMALL_PX, false);
                    canvas.text_bold(x + 10, y + 5, &title, BODY_PX, pal.ink);
                    canvas.text_sized(x + 10, y + 25, &sub, SMALL_PX, false, pal.muted);
                }
                Control::Domain(index) => {
                    canvas.segment(button.bounds, &button.label, self.domain == index, state);
                }
                Control::ToggleNotify => {
                    let on = if self.picker == Some(Picker::Shortcut) {
                        self.picker_notify
                    } else {
                        self.binding
                            .and_then(|index| self.bindings.get(index))
                            .is_some_and(|binding| binding.notify)
                    };
                    canvas.toggle_switch(button.bounds, on, state);
                }
                control => {
                    let kind = match control {
                        Control::Save | Control::Add | Control::Door => ButtonKind::Primary,
                        Control::Test if !self.tested => ButtonKind::Primary,
                        Control::BrowseSensors => ButtonKind::Primary,
                        Control::Remove => ButtonKind::Destructive,
                        _ => ButtonKind::Secondary,
                    };
                    canvas.button_styled(button.bounds, &button.label, kind, state);
                }
            }
        }
        let msg_color = self.message_tone.color(pal);
        if self.page == Page::Connection {
            let (first, second) = connection_status(self.message);
            canvas.text_sized(20, logical_height - 92, first, SMALL_PX, false, msg_color);
            canvas.text_sized(
                20,
                logical_height - 74,
                &fit_text_px(second, W - 40, SMALL_PX, false),
                SMALL_PX,
                false,
                msg_color,
            );
        } else {
            canvas.text_sized(
                20,
                logical_height - 36,
                &fit_text_px(self.message, W - 160, SMALL_PX, false),
                SMALL_PX,
                false,
                msg_color,
            );
        }
    }
}

fn bind_choice(
    bindings: &[HaBinding],
    edit_action: Option<usize>,
    entity_id: String,
    action: HaAction,
    notify: bool,
) -> Option<Choice> {
    match edit_action {
        Some(index) => Some(Choice::Update {
            index,
            binding: HaBinding {
                chord: bindings.get(index)?.chord.clone(),
                entity_id,
                action,
                notify,
            },
        }),
        None => Some(Choice::Record {
            index: None,
            binding: HaBinding {
                chord: String::new(),
                entity_id,
                action,
                notify,
            },
        }),
    }
}

fn connection_status(text: &str) -> (&str, &str) {
    let Some((end, _)) = text.char_indices().nth(86) else {
        return (text, "");
    };
    let (first, rest) = text.split_at(text[..end].rfind(' ').unwrap_or(end));
    (first, rest.trim_start())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rects_overlap(a: [u32; 4], b: [u32; 4]) -> bool {
        let [ax, ay, aw, ah] = a;
        let [bx, by, bw, bh] = b;
        ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah
    }

    fn assert_clean_layout(layout: &Layout<'_>) {
        let height = layout.height();
        let buttons = layout.buttons();
        for (i, a) in buttons.iter().enumerate() {
            assert!(
                a.bounds[1] + a.bounds[3] <= height,
                "control {:?} extends past dialog height {height}",
                a.bounds
            );
            for b in &buttons[i + 1..] {
                assert!(
                    !rects_overlap(a.bounds, b.bounds),
                    "overlapping controls {:?} and {:?}",
                    a.bounds,
                    b.bounds
                );
            }
        }
    }

    fn sample_entities() -> Vec<Entity> {
        [
            ("binary_sensor.test_status", "alpine-gatus Status", "on"),
            (
                "binary_sensor.solidtime_status",
                "alpine-syncthing Status",
                "on",
            ),
            (
                "binary_sensor.vault_status",
                "alpine-vaultwarden Status",
                "on",
            ),
            ("binary_sensor.backups_stale", "Backups Stale", "off"),
            (
                "binary_sensor.bedroom_switch_door_contact",
                "Bedroom switch Door_contact",
                "off",
            ),
            (
                "binary_sensor.pve_cloudflare_ping",
                "Cloudflare Tunnel Ping",
                "on",
            ),
            ("binary_sensor.front_door", "Front Door", "off"),
            ("light.office_lamp", "Office Lamp", "on"),
        ]
        .into_iter()
        .map(|(entity_id, friendly_name, state)| {
            serde_json::from_value(serde_json::json!({
                "entity_id": entity_id,
                "state": state,
                "attributes": { "friendly_name": friendly_name }
            }))
            .unwrap()
        })
        .collect()
    }

    fn sample_bindings() -> Vec<HaBinding> {
        (0..8)
            .map(|i| HaBinding {
                chord: format!("Cmd+Shift+{i}"),
                entity_id: format!("light.room_{i}"),
                action: HaAction::Toggle,
                notify: i % 2 == 1,
            })
            .collect()
    }

    #[test]
    fn bind_choice_updates_existing_shortcut_without_re_recording_keys() {
        let bindings = sample_bindings();
        let choice = bind_choice(
            &bindings,
            Some(2),
            "light.office_lamp".into(),
            HaAction::Off,
            true,
        );
        match choice {
            Some(Choice::Update { index, binding }) => {
                assert_eq!(index, 2);
                assert_eq!(
                    binding,
                    HaBinding {
                        chord: "Cmd+Shift+2".into(),
                        entity_id: "light.office_lamp".into(),
                        action: HaAction::Off,
                        notify: true,
                    }
                );
            }
            _ => panic!("expected Choice::Update when editing an existing shortcut's action"),
        }

        let new_choice = bind_choice(
            &bindings,
            None,
            "light.office_lamp".into(),
            HaAction::On,
            true,
        );
        match new_choice {
            Some(Choice::Record { index, binding }) => {
                assert_eq!(index, None);
                assert_eq!(
                    binding,
                    HaBinding {
                        chord: String::new(),
                        entity_id: "light.office_lamp".into(),
                        action: HaAction::On,
                        notify: true,
                    }
                );
            }
            _ => panic!("expected Choice::Record when adding a new shortcut"),
        }

        assert!(
            bind_choice(
                &bindings,
                Some(99),
                "light.office_lamp".into(),
                HaAction::Toggle,
                false,
            )
            .is_none()
        );
    }

    #[test]
    fn picker_and_list_layouts_do_not_overlap_and_render_snapshots() {
        let settings = Settings {
            url: "http://homeassistant.local:8123".into(),
            token: "secret-token".into(),
            enabled: Some(true),
            ..Settings::default()
        };
        let entities = sample_entities();
        let bindings = sample_bindings();
        let cases = [
            (
                "ha_door_picker",
                Layout {
                    settings: &settings,
                    saved: &settings,
                    entities: &entities,
                    bindings: &[],
                    shortcuts_available: true,
                    busy: false,
                    tested: true,
                    page: Page::Protection,
                    picker: Some(Picker::Door),
                    domain: 1,
                    offset: 0,
                    entity: Some(4),
                    binding: None,
                    confirm_remove: None,
                    picker_notify: false,
                    show_token: false,
                    search: "",
                    focus: Control::Close,
                    hovered: None,
                    pressed: None,
                    message: "Select a binary sensor to use for door protection.",
                    message_tone: MessageTone::Muted,
                },
            ),
            (
                "ha_shortcut_picker",
                Layout {
                    settings: &settings,
                    saved: &settings,
                    entities: &entities,
                    bindings: &bindings,
                    shortcuts_available: true,
                    busy: false,
                    tested: true,
                    page: Page::Shortcuts,
                    picker: Some(Picker::Shortcut),
                    domain: 0,
                    offset: 0,
                    entity: Some(7),
                    binding: None,
                    confirm_remove: None,
                    picker_notify: true,
                    show_token: false,
                    search: "",
                    focus: Control::Close,
                    hovered: None,
                    pressed: None,
                    message: "Select an entity, then its shortcut action.",
                    message_tone: MessageTone::Muted,
                },
            ),
            (
                "ha_shortcuts_list",
                Layout {
                    settings: &settings,
                    saved: &settings,
                    entities: &entities,
                    bindings: &bindings,
                    shortcuts_available: true,
                    busy: false,
                    tested: true,
                    page: Page::Shortcuts,
                    picker: None,
                    domain: 0,
                    offset: 0,
                    entity: None,
                    binding: Some(1),
                    confirm_remove: None,
                    picker_notify: false,
                    show_token: false,
                    search: "",
                    focus: Control::Close,
                    hovered: None,
                    pressed: None,
                    message: "Shortcuts saved.",
                    message_tone: MessageTone::Muted,
                },
            ),
            (
                "ha_shortcuts_confirm_remove",
                Layout {
                    settings: &settings,
                    saved: &settings,
                    entities: &entities,
                    bindings: &bindings,
                    shortcuts_available: true,
                    busy: false,
                    tested: true,
                    page: Page::Shortcuts,
                    picker: None,
                    domain: 0,
                    offset: 0,
                    entity: None,
                    binding: Some(1),
                    confirm_remove: Some(1),
                    picker_notify: false,
                    show_token: false,
                    search: "",
                    focus: Control::Remove,
                    hovered: None,
                    pressed: None,
                    message: "Click Confirm remove again to delete 'Cmd+Shift+1'.",
                    message_tone: MessageTone::Error,
                },
            ),
            (
                "ha_connection",
                Layout {
                    settings: &settings,
                    saved: &Settings::default(),
                    entities: &[],
                    bindings: &[],
                    shortcuts_available: true,
                    busy: false,
                    tested: true,
                    page: Page::Connection,
                    picker: None,
                    domain: 0,
                    offset: 0,
                    entity: None,
                    binding: None,
                    confirm_remove: None,
                    picker_notify: false,
                    show_token: false,
                    search: "",
                    focus: Control::Field(Field::Url),
                    hovered: None,
                    pressed: None,
                    message: "Connected. Save the connection to use Home Assistant features.",
                    message_tone: MessageTone::Success,
                },
            ),
        ];
        let snap_dir = std::env::var_os("HEXA_SNAPSHOT_DIR").map(std::path::PathBuf::from);
        for (name, layout) in cases {
            assert_clean_layout(&layout);
            let height = layout.height();
            let mut canvas = Canvas::new(W, height, palette::BACKGROUND);
            let mut editor = TextEdit::at_end(&settings.url);
            layout.paint(&mut canvas, &mut editor, true, false, W * 2, height * 2);
            super::super::dialog_canvas::write_snapshot_png(
                &canvas,
                (W * 2, height * 2),
                snap_dir.as_deref(),
                name,
            );
        }
    }
}
