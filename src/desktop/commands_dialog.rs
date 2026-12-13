//! Local allowlist editor and tester for Home Assistant custom command buttons.
use super::dialog_canvas::{
    BODY_PX, BadgeTone, ButtonKind, Canvas, CaretBlink, ControlState, MessageTone, SMALL_PX,
    TOGGLE_W, TextEdit, ThemeMode, button_width, column_at_px, fit_text_px, hit_test,
    logical_cursor, measure_text, measure_text_f32, palette,
};
use crate::{
    agent::validate_key_combo,
    mqtt_config::{Config, CustomCommand},
};
use anyhow::{Result, anyhow, ensure};
use std::{num::NonZeroU32, path::PathBuf, rc::Rc, time::Instant};
use tao::{
    dpi::LogicalSize,
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::EventLoopWindowTarget,
    keyboard::{KeyCode, ModifiersState},
    window::{CursorIcon, Window},
};

const W: u32 = 712;
const LEFT: u32 = 24;
const RIGHT: u32 = W - LEFT;
const CONTENT_W: u32 = RIGHT - LEFT;
const LIST_TOP: u32 = 80;
const ROW_HEIGHT: u32 = 56;
const ROW_STEP: u32 = 64;
const PAGE_SIZE: usize = 5;
const FIELD_X: u32 = 164;
const FIELD_W: u32 = RIGHT - FIELD_X;
const TIMEOUT_W: u32 = 120;
const FIELD_COLUMNS: usize = 56;
const TIMEOUT_COLUMNS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Program,
    Url,
    Keys,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Program, Self::Url, Self::Keys];

    fn label(self) -> &'static str {
        match self {
            Self::Program => "Program",
            Self::Url => "URL",
            Self::Keys => "Key combo",
        }
    }

    fn pill_label(self) -> &'static str {
        match self {
            Self::Program => "Program",
            Self::Url => "URL",
            Self::Keys => "Keys",
        }
    }

    fn for_command(cmd: &CustomCommand) -> Self {
        if cmd.url.is_some() {
            Self::Url
        } else if cmd.keys.is_some() {
            Self::Keys
        } else {
            Self::Program
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Name,
    Program,
    Args,
    Timeout,
    Url,
    Keys,
}

impl Field {
    fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Program => "Program",
            Self::Args => "Arguments",
            Self::Timeout => "Timeout (s)",
            Self::Url => "URL",
            Self::Keys => "Key combo",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::Name => "e.g. Open Home Assistant",
            Self::Program => {
                if cfg!(windows) {
                    r"e.g. C:\Tools\backup.exe"
                } else if cfg!(target_os = "macos") {
                    "e.g. /usr/bin/osascript"
                } else {
                    "e.g. /usr/local/bin/backup.sh"
                }
            }
            Self::Args => {
                if cfg!(target_os = "macos") {
                    r#"Optional, e.g. -e "beep""#
                } else {
                    "Optional, e.g. --quick"
                }
            }
            Self::Timeout => "30",
            Self::Url => "https://homeassistant.local:8123",
            Self::Keys => {
                if cfg!(target_os = "macos") {
                    "e.g. Cmd+Shift+M"
                } else {
                    "e.g. Ctrl+Shift+M"
                }
            }
        }
    }

    fn max_bytes(self) -> usize {
        match self {
            Self::Name => 64,
            Self::Timeout => 4,
            Self::Keys => 64,
            Self::Program | Self::Args | Self::Url => 1024,
        }
    }

    fn columns(self) -> usize {
        if self == Self::Timeout {
            TIMEOUT_COLUMNS
        } else {
            FIELD_COLUMNS
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
    Row(usize),
    PrevPage,
    NextPage,
    Add,
    Edit,
    TestList,
    ToggleExposeList,
    Remove,
    Close,
    Kind(Kind),
    Field(Field),
    ToggleExposeEdit,
    TestEdit,
    CancelEdit,
    SaveEdit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Draft {
    index: Option<usize>,
    kind: Kind,
    name: String,
    preserved_id: Option<String>,
    program: String,
    args: String,
    timeout: String,
    url: String,
    keys: String,
    enabled: bool,
    preserved_icon: Option<String>,
    preserved_working_dir: Option<PathBuf>,
}

impl Draft {
    fn new_empty() -> Self {
        Self {
            index: None,
            kind: Kind::Program,
            name: String::new(),
            preserved_id: None,
            program: String::new(),
            args: String::new(),
            timeout: String::new(),
            url: String::new(),
            keys: String::new(),
            enabled: true,
            preserved_icon: None,
            preserved_working_dir: None,
        }
    }

    fn from_command(index: usize, cmd: &CustomCommand) -> Self {
        Self {
            index: Some(index),
            kind: Kind::for_command(cmd),
            name: cmd.name.clone(),
            preserved_id: Some(cmd.id.clone()),
            program: cmd.program.clone().unwrap_or_default(),
            args: join_args(&cmd.args),
            timeout: cmd.timeout_secs.map_or_else(String::new, |t| t.to_string()),
            url: cmd.url.clone().unwrap_or_default(),
            keys: cmd.keys.clone().unwrap_or_default(),
            enabled: cmd.enabled,
            preserved_icon: cmd.icon.clone(),
            preserved_working_dir: cmd.working_dir.clone(),
        }
    }

    fn field_value(&self, field: Field) -> &str {
        match field {
            Field::Name => &self.name,
            Field::Program => &self.program,
            Field::Args => &self.args,
            Field::Timeout => &self.timeout,
            Field::Url => &self.url,
            Field::Keys => &self.keys,
        }
    }

    fn field_mut(&mut self, field: Field) -> &mut String {
        match field {
            Field::Name => &mut self.name,
            Field::Program => &mut self.program,
            Field::Args => &mut self.args,
            Field::Timeout => &mut self.timeout,
            Field::Url => &mut self.url,
            Field::Keys => &mut self.keys,
        }
    }

    fn build(&self, existing: &[CustomCommand]) -> Result<CustomCommand> {
        let name = self.name.trim().to_owned();
        ensure!(!name.is_empty(), "Enter a name for this command.");
        let id = self
            .preserved_id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| unique_id(&name, existing, self.index));
        let mut cmd = CustomCommand {
            id,
            name,
            icon: self.preserved_icon.clone(),
            enabled: self.enabled,
            url: None,
            program: None,
            args: Vec::new(),
            working_dir: None,
            keys: None,
            timeout_secs: None,
        };
        match self.kind {
            Kind::Program => {
                let program = self.program.trim();
                ensure!(!program.is_empty(), "Enter a program path or command name.");
                cmd.program = Some(program.to_owned());
                cmd.args = split_args(&self.args)?;
                cmd.working_dir = self.preserved_working_dir.clone();
                let timeout = self.timeout.trim();
                if !timeout.is_empty() {
                    let secs = timeout
                        .parse::<u32>()
                        .map_err(|_| anyhow!("Timeout must be a number from 1 to 300."))?;
                    cmd.timeout_secs = Some(secs);
                }
            }
            Kind::Url => {
                let url = self.url.trim();
                ensure!(!url.is_empty(), "Enter an http:// or https:// URL.");
                cmd.url = Some(url.to_owned());
            }
            Kind::Keys => {
                let keys = self.keys.trim();
                ensure!(!keys.is_empty(), "Enter a key combo (e.g. Ctrl+Shift+M).");
                validate_key_combo(keys)?;
                cmd.keys = Some(keys.to_owned());
            }
        }
        cmd.validate()?;
        Ok(cmd)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Mode {
    List,
    Edit(Box<Draft>),
}

pub(super) enum Choice {
    Close,
    Test(u64, CustomCommand),
    Save { cfg: Config, summary: String },
}

struct Button {
    bounds: [u32; 4],
    label: String,
    control: Control,
    primary: bool,
}

pub(super) struct Dialog {
    pub window: Rc<Window>,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    canvas: Canvas,
    canvas_height: u32,
    cfg: Config,
    mode: Mode,
    selected: Option<usize>,
    confirm_remove: Option<usize>,
    offset: usize,
    focus: Control,
    cursor: (f64, f64),
    modifiers: ModifiersState,
    editor: TextEdit,
    window_focused: bool,
    blink: CaretBlink,
    testing: Option<u64>,
    saving: bool,
    request: u64,
    hovered: Option<Control>,
    pressed: Option<Control>,
    hit_boxes: Vec<([u32; 4], Control)>,
    message: String,
    message_tone: MessageTone,
    theme_mode: ThemeMode,
    single_edit: bool,
}

impl Dialog {
    pub fn new_edit<T: 'static>(
        target: &EventLoopWindowTarget<T>,
        cfg: Config,
        edit_index: Option<usize>,
        theme_mode: ThemeMode,
    ) -> Result<Self> {
        let draft = match edit_index.and_then(|i| cfg.custom_commands.get(i).map(|c| (i, c))) {
            Some((i, cmd)) => Draft::from_command(i, cmd),
            None => Draft::new_empty(),
        };
        let title = if draft.index.is_some() {
            "Edit custom command"
        } else {
            "Add custom command"
        };
        let editor = TextEdit::at_end(&draft.name);
        let mode = Mode::Edit(Box::new(draft));
        let focus = Control::Field(Field::Name);
        let initial_layout = Layout {
            cfg: &cfg,
            mode: &mode,
            selected: edit_index,
            confirm_remove: None,
            offset: 0,
            focus,
            hovered: None,
            pressed: None,
            testing: false,
            saving: false,
            message: "",
            message_tone: MessageTone::Muted,
        };
        let height = initial_layout.height();
        let builder = super::dialog_canvas::dialog_window(title, W, height, theme_mode);
        let window = Rc::new(builder.build(target)?);
        super::dialog_canvas::center_window(&window);
        let context = softbuffer::Context::new(window.clone())
            .map_err(|e| anyhow!("Commands display: {e}"))?;
        let surface = softbuffer::Surface::new(&context, window.clone())
            .map_err(|e| anyhow!("Commands surface: {e}"))?;
        let mut canvas = Canvas::new(W, height, palette::BACKGROUND);
        canvas.set_theme(theme_mode.resolve(window.theme()));
        let dialog = Self {
            window,
            surface,
            canvas,
            canvas_height: height,
            cfg,
            mode,
            selected: edit_index,
            confirm_remove: None,
            offset: 0,
            focus,
            cursor: (0.0, 0.0),
            modifiers: ModifiersState::empty(),
            editor,
            window_focused: true,
            blink: CaretBlink::default(),
            testing: None,
            saving: false,
            request: 0,
            hovered: None,
            pressed: None,
            hit_boxes: Vec::with_capacity(20),
            message: String::new(),
            message_tone: MessageTone::Muted,
            theme_mode,
            single_edit: true,
        };
        dialog.window.set_always_on_top(true);
        dialog.show();
        Ok(dialog)
    }

    pub fn is_single_edit(&self) -> bool {
        self.single_edit
    }

    pub fn show(&self) {
        super::dialog_canvas::focus_window(&self.window);
    }

    pub(super) fn caret_deadline(&mut self, now: Instant) -> Option<Instant> {
        let editing = self.window_focused
            && !self.is_busy()
            && matches!(self.mode, Mode::Edit(_))
            && matches!(self.focus, Control::Field(_));
        let (deadline, redraw) = self.blink.advance(editing, now);
        if redraw {
            self.window.request_redraw();
        }
        deadline
    }

    fn is_busy(&self) -> bool {
        self.testing.is_some() || self.saving
    }

    pub fn finish_test(&mut self, request: u64, name: &str, result: Result<(), String>) {
        if self.testing != Some(request) {
            return;
        }
        self.testing = None;
        match result {
            Ok(()) => self.show_message(format!("Test succeeded: '{name}'."), MessageTone::Success),
            Err(error) => self.show_message(format!("Test failed: {error}"), MessageTone::Error),
        }
    }

    pub fn saved(&mut self, cfg: Config, summary: String) {
        self.saving = false;
        self.cfg = cfg;
        let len = self.cfg.custom_commands.len();
        if len == 0 {
            self.selected = None;
            self.offset = 0;
        } else {
            let sel = self.selected.unwrap_or(0).min(len - 1);
            self.selected = Some(sel);
            self.offset = (sel / PAGE_SIZE) * PAGE_SIZE;
        }
        self.mode = Mode::List;
        self.confirm_remove = None;
        self.focus = self.selected.map_or(Control::Add, Control::Row);
        self.sync_layout();
        self.show_message(summary, MessageTone::Success);
    }

    pub fn save_failed(&mut self, error: String) {
        self.saving = false;
        self.show_message(format!("Could not save: {error}"), MessageTone::Error);
    }

    fn show_message(&mut self, message: impl Into<String>, tone: MessageTone) {
        self.message = message.into();
        self.message_tone = tone;
        self.window.request_redraw();
    }

    fn layout(&self) -> Layout<'_> {
        Layout {
            cfg: &self.cfg,
            mode: &self.mode,
            selected: self.selected,
            confirm_remove: self.confirm_remove,
            offset: self.offset,
            focus: self.focus,
            hovered: self.hovered,
            pressed: self.pressed,
            testing: self.testing.is_some(),
            saving: self.saving,
            message: &self.message,
            message_tone: self.message_tone,
        }
    }

    fn sync_layout(&mut self) {
        let height = self.layout().height();
        if height != self.canvas_height {
            self.canvas_height = height;
            let pal = self.canvas.palette();
            self.canvas = Canvas::new(W, height, pal.background);
            self.canvas.set_palette(pal);
            self.window.set_inner_size(LogicalSize::new(W, height));
        }
    }

    fn buttons(&self) -> Vec<Button> {
        self.layout().buttons()
    }

    fn focus_field(&mut self, field: Field) {
        self.focus = Control::Field(field);
        if let Mode::Edit(draft) = &self.mode {
            self.editor = TextEdit::at_end(draft.field_value(field));
        }
        self.blink.reset();
        self.window.request_redraw();
    }

    fn begin_add(&mut self) {
        self.mode = Mode::Edit(Box::new(Draft::new_empty()));
        self.message.clear();
        self.focus_field(Field::Name);
        self.sync_layout();
    }

    fn begin_edit(&mut self, index: usize) {
        let Some(cmd) = self.cfg.custom_commands.get(index) else {
            return;
        };
        self.mode = Mode::Edit(Box::new(Draft::from_command(index, cmd)));
        self.message.clear();
        self.focus_field(Field::Name);
        self.sync_layout();
    }

    fn cancel_edit(&mut self) {
        self.mode = Mode::List;
        self.testing = None;
        self.message.clear();
        self.focus = self.selected.map_or(Control::Add, Control::Row);
        self.sync_layout();
        self.window.request_redraw();
    }

    fn start_test(&mut self, cmd: CustomCommand) -> Choice {
        self.request = self.request.wrapping_add(1);
        self.testing = Some(self.request);
        let msg = format!("Testing '{}'...", cmd.name);
        self.show_message(msg, MessageTone::Muted);
        Choice::Test(self.request, cmd)
    }

    fn start_save(&mut self, cfg: Config, summary: String) -> Choice {
        self.saving = true;
        self.show_message("Saving...", MessageTone::Muted);
        Choice::Save { cfg, summary }
    }

    fn activate(&mut self, control: Control) -> Option<Choice> {
        if self.is_busy() {
            return None;
        }
        if control != Control::Remove {
            self.confirm_remove = None;
        }
        match control {
            Control::Row(index) => {
                if index < self.cfg.custom_commands.len() {
                    self.selected = Some(index);
                    self.focus = Control::Row(index);
                    self.window.request_redraw();
                }
                None
            }
            Control::PrevPage => {
                self.offset = self.offset.saturating_sub(PAGE_SIZE);
                self.selected = (!self.cfg.custom_commands.is_empty()).then_some(self.offset);
                self.sync_layout();
                self.window.request_redraw();
                None
            }
            Control::NextPage => {
                if self.offset + PAGE_SIZE < self.cfg.custom_commands.len() {
                    self.offset += PAGE_SIZE;
                    self.selected = Some(self.offset);
                    self.sync_layout();
                    self.window.request_redraw();
                }
                None
            }
            Control::Add => {
                self.begin_add();
                None
            }
            Control::Edit => {
                if let Some(index) = self.selected {
                    self.begin_edit(index);
                }
                None
            }
            Control::TestList => {
                let cmd = self
                    .selected
                    .and_then(|i| self.cfg.custom_commands.get(i))
                    .cloned()?;
                Some(self.start_test(cmd))
            }
            Control::ToggleExposeList => {
                let index = self.selected?;
                let mut cfg = self.cfg.clone();
                let cmd = cfg.custom_commands.get_mut(index)?;
                cmd.enabled = !cmd.enabled;
                let enabled = cmd.enabled;
                let name = cmd.name.clone();
                let summary = if enabled {
                    format!("Exposed '{name}' to Home Assistant.")
                } else {
                    format!("Hidden '{name}' from Home Assistant.")
                };
                Some(self.start_save(cfg, summary))
            }
            Control::Remove => {
                let index = self.selected?;
                let target = self.cfg.custom_commands.get(index)?;
                if self.confirm_remove != Some(index) {
                    self.confirm_remove = Some(index);
                    let name = target.name.clone();
                    self.focus = Control::Remove;
                    self.show_message(
                        format!("Click Confirm remove again to delete '{name}'."),
                        MessageTone::Error,
                    );
                    return None;
                }
                self.confirm_remove = None;
                let mut cfg = self.cfg.clone();
                let removed = cfg.custom_commands.remove(index);
                self.selected = if cfg.custom_commands.is_empty() {
                    None
                } else {
                    Some(index.min(cfg.custom_commands.len() - 1))
                };
                let summary = format!("Removed '{}'.", removed.name);
                Some(self.start_save(cfg, summary))
            }
            Control::Close => Some(Choice::Close),
            Control::Kind(kind) => {
                if let Mode::Edit(draft) = &mut self.mode
                    && draft.kind != kind
                {
                    draft.kind = kind;
                    self.focus = Control::Kind(kind);
                    self.message.clear();
                    self.sync_layout();
                    self.window.request_redraw();
                }
                None
            }
            Control::Field(field) => {
                self.focus_field(field);
                None
            }
            Control::ToggleExposeEdit => {
                if let Mode::Edit(draft) = &mut self.mode {
                    draft.enabled = !draft.enabled;
                    self.focus = Control::ToggleExposeEdit;
                    self.window.request_redraw();
                }
                None
            }
            Control::TestEdit => {
                let Mode::Edit(draft) = &self.mode else {
                    return None;
                };
                match draft.build(&self.cfg.custom_commands) {
                    Ok(cmd) => Some(self.start_test(cmd)),
                    Err(error) => {
                        self.show_message(error.to_string(), MessageTone::Error);
                        None
                    }
                }
            }
            Control::CancelEdit => {
                if self.single_edit {
                    Some(Choice::Close)
                } else {
                    self.cancel_edit();
                    None
                }
            }
            Control::SaveEdit => {
                let Mode::Edit(draft) = &self.mode else {
                    return None;
                };
                match draft.build(&self.cfg.custom_commands) {
                    Ok(cmd) => {
                        let mut cfg = self.cfg.clone();
                        let name = cmd.name.clone();
                        let exposed = cmd.enabled;
                        let target_index = match draft.index {
                            Some(index) if index < cfg.custom_commands.len() => {
                                cfg.custom_commands[index] = cmd;
                                index
                            }
                            _ => {
                                cfg.custom_commands.push(cmd);
                                cfg.custom_commands.len() - 1
                            }
                        };
                        self.selected = Some(target_index);
                        let summary = if exposed {
                            format!("Saved '{name}'.")
                        } else {
                            format!("Saved '{name}' (hidden from Home Assistant).")
                        };
                        Some(self.start_save(cfg, summary))
                    }
                    Err(error) => {
                        self.show_message(error.to_string(), MessageTone::Error);
                        None
                    }
                }
            }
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
        let (x, _) = logical_cursor(self.cursor, self.window.inner_size(), W, self.canvas_height);
        if self.focus != Control::Field(field) {
            self.focus_field(field);
        }
        if let Mode::Edit(draft) = &self.mode {
            let raw = draft.field_value(field).to_owned();
            let cols = field.columns();
            let (visible, _) = self.editor.visible(&raw, cols, false);
            let column = column_at_px(&visible, (x - f64::from(bounds[0]) - 10.0) as f32, BODY_PX);
            self.editor.place(raw.chars().count(), column, cols);
        }
    }

    pub(super) fn input(&mut self, event: WindowEvent<'_>) -> Option<Choice> {
        match event {
            WindowEvent::CloseRequested => return Some(Choice::Close),
            WindowEvent::ThemeChanged(theme) => {
                self.canvas.set_theme(self.theme_mode.resolve(theme));
                self.window.request_redraw();
            }
            WindowEvent::Focused(focused) => {
                self.window_focused = focused;
                if focused {
                    self.blink.reset();
                } else {
                    self.pressed = None;
                }
                self.window.request_redraw();
            }
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers,
            WindowEvent::CursorLeft { .. } => {
                if self.hovered.take().is_some() || self.pressed.take().is_some() {
                    self.window.set_cursor_icon(CursorIcon::Default);
                    self.window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x, position.y);
                let next = if self.is_busy() {
                    None
                } else {
                    self.hit_control().map(|(c, _)| c)
                };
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
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.window.request_redraw();
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                if self.is_busy() {
                    return None;
                }
                if let Some((control, bounds)) = self.hit_control() {
                    if let Control::Field(field) = control {
                        self.place_cursor_in_field(field, bounds);
                        self.blink.reset();
                        self.window.request_redraw();
                        return None;
                    }
                    self.pressed = Some(control);
                    self.window.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                let was_pressed = self.pressed.take();
                if self.is_busy() {
                    return None;
                }
                if let Some((control, _)) = self.hit_control()
                    && !matches!(control, Control::Field(_))
                    && was_pressed == Some(control)
                {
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
                if self.is_busy() {
                    return None;
                }
                if let Some((Control::Field(field), bounds)) = self.hit_control() {
                    self.place_cursor_in_field(field, bounds);
                    if let Mode::Edit(draft) = &mut self.mode {
                        let value = draft.field_mut(field);
                        match self.editor.paste(value, field.max_bytes()) {
                            Ok(true) => self.message.clear(),
                            Ok(false) => {}
                            Err(msg) => self.show_message(msg, MessageTone::Error),
                        }
                    }
                    self.blink.reset();
                    self.window.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                if self.is_busy() {
                    return None;
                }
                let code = event.physical_key;
                if code == KeyCode::Escape {
                    if self.confirm_remove.take().is_some() {
                        self.message.clear();
                        self.window.request_redraw();
                        return None;
                    }
                    return match self.mode {
                        Mode::List => Some(Choice::Close),
                        Mode::Edit(_) if self.single_edit => Some(Choice::Close),
                        Mode::Edit(_) => {
                            self.cancel_edit();
                            None
                        }
                    };
                }
                if code == KeyCode::Tab {
                    self.confirm_remove = None;
                    let buttons = self.buttons();
                    if buttons.is_empty() {
                        return None;
                    }
                    let focused = buttons.iter().position(|b| b.control == self.focus);
                    let index = match (focused, self.modifiers.shift_key()) {
                        (Some(i), false) => (i + 1) % buttons.len(),
                        (Some(i), true) => (i + buttons.len() - 1) % buttons.len(),
                        (None, false) => 0,
                        (None, true) => buttons.len() - 1,
                    };
                    let next = buttons[index].control;
                    if let Control::Field(field) = next {
                        self.focus_field(field);
                    } else {
                        self.focus = next;
                        self.blink.reset();
                        self.window.request_redraw();
                    }
                    return None;
                }
                if let (Mode::Edit(draft), Control::Field(field)) = (&mut self.mode, self.focus) {
                    if matches!(code, KeyCode::Enter | KeyCode::NumpadEnter) && !event.repeat {
                        return self.activate(Control::SaveEdit);
                    }
                    let changed = {
                        let value = draft.field_mut(field);
                        self.editor
                            .key(value, &event, self.modifiers, field.max_bytes(), false)
                    };
                    match changed {
                        Ok(true) => self.message.clear(),
                        Ok(false) => {}
                        Err(msg) => self.show_message(msg, MessageTone::Error),
                    }
                    self.blink.reset();
                    self.window.request_redraw();
                    return None;
                }
                if matches!(code, KeyCode::Enter | KeyCode::NumpadEnter | KeyCode::Space)
                    && !event.repeat
                    && self.buttons().iter().any(|b| b.control == self.focus)
                {
                    return self.activate(self.focus);
                }
            }
            _ => {}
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
            cfg: &self.cfg,
            mode: &self.mode,
            selected: self.selected,
            confirm_remove: self.confirm_remove,
            offset: self.offset,
            focus: self.focus,
            hovered: self.hovered,
            pressed: self.pressed,
            testing: self.testing.is_some(),
            saving: self.saving,
            message: &self.message,
            message_tone: self.message_tone,
        };
        let buttons = layout.buttons();
        self.hit_boxes.clear();
        self.hit_boxes
            .extend(buttons.iter().map(|b| (b.bounds, b.control)));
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
    cfg: &'a Config,
    mode: &'a Mode,
    selected: Option<usize>,
    confirm_remove: Option<usize>,
    offset: usize,
    focus: Control,
    hovered: Option<Control>,
    pressed: Option<Control>,
    testing: bool,
    saving: bool,
    message: &'a str,
    message_tone: MessageTone,
}

impl Layout<'_> {
    fn list_visible_count(&self) -> usize {
        self.cfg
            .custom_commands
            .len()
            .saturating_sub(self.offset)
            .min(PAGE_SIZE)
    }

    fn list_has_pagination(&self) -> bool {
        self.cfg.custom_commands.len() > PAGE_SIZE
    }

    fn list_toolbar_top(&self) -> u32 {
        let list_bottom = if self.cfg.custom_commands.is_empty() {
            LIST_TOP + 96
        } else {
            let rows_end = LIST_TOP + self.list_visible_count() as u32 * ROW_STEP - 8;
            if self.list_has_pagination() {
                rows_end + 44
            } else {
                rows_end
            }
        };
        list_bottom + 16
    }

    fn edit_fields(kind: Kind) -> &'static [(Field, u32, u32)] {
        match kind {
            Kind::Program => &[
                (Field::Name, 128, FIELD_W),
                (Field::Program, 174, FIELD_W),
                (Field::Args, 220, FIELD_W),
                (Field::Timeout, 266, TIMEOUT_W),
            ],
            Kind::Url => &[(Field::Name, 128, FIELD_W), (Field::Url, 174, FIELD_W)],
            Kind::Keys => &[(Field::Name, 128, FIELD_W), (Field::Keys, 174, FIELD_W)],
        }
    }

    fn edit_expose_top(kind: Kind) -> u32 {
        match kind {
            Kind::Program => 314,
            Kind::Url => 222,
            Kind::Keys => 240,
        }
    }

    fn message_top(&self) -> u32 {
        match self.mode {
            Mode::List => self.list_toolbar_top() + 44,
            Mode::Edit(draft) => Self::edit_expose_top(draft.kind) + 46,
        }
    }

    fn footer_top(&self) -> u32 {
        self.message_top() + 36
    }

    fn height(&self) -> u32 {
        self.footer_top() + 52
    }

    fn buttons(&self) -> Vec<Button> {
        let mut out = Vec::new();
        match self.mode {
            Mode::List => {
                let count = self.list_visible_count();
                for slot in 0..count {
                    let index = self.offset + slot;
                    let y = LIST_TOP + slot as u32 * ROW_STEP;
                    out.push(Button {
                        bounds: [LEFT, y, CONTENT_W, ROW_HEIGHT],
                        label: String::new(),
                        control: Control::Row(index),
                        primary: false,
                    });
                }
                if self.list_has_pagination() {
                    let pag_y = LIST_TOP + count as u32 * ROW_STEP + 2;
                    if self.offset > 0 {
                        out.push(Button {
                            bounds: [LEFT, pag_y, 92, 30],
                            label: "Previous".into(),
                            control: Control::PrevPage,
                            primary: false,
                        });
                    }
                    if self.offset + PAGE_SIZE < self.cfg.custom_commands.len() {
                        out.push(Button {
                            bounds: [RIGHT - 76, pag_y, 76, 30],
                            label: "Next".into(),
                            control: Control::NextPage,
                            primary: false,
                        });
                    }
                }
                let toolbar_y = self.list_toolbar_top();
                let mut x = LEFT;
                let add_w = button_width("Add command", 24);
                out.push(Button {
                    bounds: [x, toolbar_y, add_w, 34],
                    label: "Add command".into(),
                    control: Control::Add,
                    primary: true,
                });
                x += add_w + 8;
                if let Some(cmd) = self.selected.and_then(|i| self.cfg.custom_commands.get(i)) {
                    for (label, control) in [
                        ("Edit", Control::Edit),
                        (
                            if self.testing { "Testing..." } else { "Test" },
                            Control::TestList,
                        ),
                        (
                            if cmd.enabled { "Hide" } else { "Expose" },
                            Control::ToggleExposeList,
                        ),
                    ] {
                        let w = button_width(label, 24);
                        out.push(Button {
                            bounds: [x, toolbar_y, w, 34],
                            label: label.into(),
                            control,
                            primary: false,
                        });
                        x += w + 8;
                    }
                    let remove_label =
                        if self.confirm_remove.is_some() && self.confirm_remove == self.selected {
                            "Confirm remove"
                        } else {
                            "Remove"
                        };
                    let remove_w = button_width(remove_label, 24);
                    out.push(Button {
                        bounds: [RIGHT - remove_w, toolbar_y, remove_w, 34],
                        label: remove_label.into(),
                        control: Control::Remove,
                        primary: false,
                    });
                }
                let footer_y = self.footer_top();
                let close_w = button_width("Close", 30);
                out.push(Button {
                    bounds: [RIGHT - close_w, footer_y, close_w, 36],
                    label: "Close".into(),
                    control: Control::Close,
                    primary: false,
                });
            }
            Mode::Edit(draft) => {
                let mut kx = FIELD_X;
                for kind in Kind::ALL {
                    let kw = button_width(kind.label(), 26);
                    out.push(Button {
                        bounds: [kx, 80, kw, 34],
                        label: kind.label().into(),
                        control: Control::Kind(kind),
                        primary: draft.kind == kind,
                    });
                    kx += kw + 8;
                }
                for &(field, y, width) in Self::edit_fields(draft.kind) {
                    out.push(Button {
                        bounds: [FIELD_X, y, width, 34],
                        label: String::new(),
                        control: Control::Field(field),
                        primary: false,
                    });
                }
                let expose_y = Self::edit_expose_top(draft.kind);
                out.push(Button {
                    bounds: [FIELD_X, expose_y, TOGGLE_W, 34],
                    label: if draft.enabled { "On" } else { "Off" }.into(),
                    control: Control::ToggleExposeEdit,
                    primary: draft.enabled,
                });
                let footer_y = self.footer_top();
                let test_label = if self.testing { "Testing..." } else { "Test" };
                let test_w = button_width(test_label, 28);
                out.push(Button {
                    bounds: [LEFT, footer_y, test_w, 36],
                    label: test_label.into(),
                    control: Control::TestEdit,
                    primary: false,
                });
                let save_label = if self.saving { "Saving..." } else { "Save" };
                let save_w = button_width(save_label, 34).max(96);
                let cancel_w = button_width("Cancel", 30).max(90);
                out.push(Button {
                    bounds: [RIGHT - save_w - 10 - cancel_w, footer_y, cancel_w, 36],
                    label: "Cancel".into(),
                    control: Control::CancelEdit,
                    primary: false,
                });
                out.push(Button {
                    bounds: [RIGHT - save_w, footer_y, save_w, 36],
                    label: save_label.into(),
                    control: Control::SaveEdit,
                    primary: true,
                });
            }
        }
        out
    }

    #[cfg(test)]
    fn paint(
        &self,
        canvas: &mut Canvas,
        editor: &mut TextEdit,
        window_focused: bool,
        caret_visible: bool,
        physical_w: u32,
        physical_h: u32,
    ) {
        let buttons = self.buttons();
        self.paint_buttons(
            &buttons,
            canvas,
            editor,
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
        editor: &mut TextEdit,
        window_focused: bool,
        caret_visible: bool,
        physical_w: u32,
        physical_h: u32,
    ) {
        let pal = canvas.palette();
        let height = self.height();
        canvas.resize_surface(W, height, physical_w, physical_h);
        canvas.clear_background();

        let (heading, subtitle) = match self.mode {
            Mode::List => (
                "Custom commands",
                "Local allowlisted actions exposed to Home Assistant as MQTT buttons.",
            ),
            Mode::Edit(draft) if draft.index.is_some() => (
                "Edit custom command",
                "Runs locally on this device when pressed in Home Assistant.",
            ),
            Mode::Edit(_) => (
                "Add custom command",
                "Runs locally on this device when pressed in Home Assistant.",
            ),
        };
        canvas.text(LEFT, 18, heading, 2, pal.ink);
        canvas.text_sized(LEFT, 48, subtitle, SMALL_PX, false, pal.muted);

        match self.mode {
            Mode::List => self.paint_list(canvas, buttons),
            Mode::Edit(draft) => self.paint_edit(
                canvas,
                draft,
                buttons,
                editor,
                window_focused,
                caret_visible,
            ),
        }

        let msg_y = self.message_top();
        let (msg_text, msg_tone) = if !self.message.is_empty() {
            (self.message.to_owned(), self.message_tone)
        } else if matches!(self.mode, Mode::List) && self.cfg.host.is_empty() {
            (
                "Connect an MQTT broker in Connections to expose buttons to Home Assistant.".into(),
                MessageTone::Muted,
            )
        } else {
            (String::new(), MessageTone::Muted)
        };
        if !msg_text.is_empty() {
            let line = fit_text_px(&msg_text, CONTENT_W, SMALL_PX, false);
            canvas.text_sized(LEFT, msg_y, &line, SMALL_PX, false, msg_tone.color(pal));
        }

        canvas.footer_divider(LEFT, RIGHT, self.footer_top() - 12);

        for button in buttons {
            if matches!(button.control, Control::Row(_) | Control::Field(_)) {
                continue;
            }
            let disabled = matches!(button.control, Control::SaveEdit) && self.saving
                || matches!(button.control, Control::TestList | Control::TestEdit) && self.testing;
            let state = ControlState {
                hovered: self.hovered == Some(button.control),
                pressed: self.pressed == Some(button.control),
                focused: self.focus == button.control,
                disabled,
            };
            match button.control {
                Control::Kind(_) => {
                    canvas.segment(button.bounds, &button.label, button.primary, state);
                }
                Control::ToggleExposeEdit => {
                    canvas.toggle_switch(button.bounds, button.primary, state);
                }
                Control::Remove => {
                    canvas.button_styled(
                        button.bounds,
                        &button.label,
                        ButtonKind::Destructive,
                        state,
                    );
                }
                _ => {
                    let kind = if button.primary {
                        ButtonKind::Primary
                    } else {
                        ButtonKind::Secondary
                    };
                    canvas.button_styled(button.bounds, &button.label, kind, state);
                }
            }
        }
    }

    fn paint_list(&self, canvas: &mut Canvas, buttons: &[Button]) {
        let pal = canvas.palette();
        if self.cfg.custom_commands.is_empty() {
            canvas.card([LEFT, LIST_TOP, CONTENT_W, 96], 8, pal.border, pal.surface);
            canvas.text_bold(
                LEFT + 16,
                LIST_TOP + 22,
                "No custom commands yet",
                BODY_PX,
                pal.ink,
            );
            canvas.text_sized(
                LEFT + 16,
                LIST_TOP + 48,
                "Click Add command to configure a local program, URL, or key combo.",
                SMALL_PX,
                false,
                pal.muted,
            );
            return;
        }

        for button in buttons {
            let Control::Row(index) = button.control else {
                continue;
            };
            let Some(cmd) = self.cfg.custom_commands.get(index) else {
                continue;
            };
            let [x, y, width, height] = button.bounds;
            let selected = self.selected == Some(index);
            let focused = self.focus == Control::Row(index);
            let hovered = self.hovered == Some(Control::Row(index));
            let border = if selected || focused {
                pal.focus
            } else if hovered {
                pal.border_strong
            } else {
                pal.border
            };
            let fill = if selected {
                pal.accent_bg
            } else if hovered {
                pal.surface_hover
            } else {
                pal.surface
            };
            canvas.card([x, y, width, height], 8, border, fill);

            let (exp_label, exp_tone) = if cmd.enabled {
                ("Exposed", BadgeTone::Success)
            } else {
                ("Hidden", BadgeTone::Muted)
            };
            let exp_w = Canvas::pill_tone_width(exp_label);
            let exp_x = x + width - 12 - exp_w;
            canvas.pill_tone(exp_x, y + 7, exp_label, exp_tone);

            let kind_label = Kind::for_command(cmd).pill_label();
            let kind_w = Canvas::pill_tone_width(kind_label);
            let kind_x = exp_x - 6 - kind_w;
            canvas.pill_tone(kind_x, y + 7, kind_label, BadgeTone::Muted);

            let name_budget = kind_x.saturating_sub(x + 24);
            let name = fit_text_px(cmd.name.trim(), name_budget, BODY_PX, true);
            canvas.text_bold(x + 14, y + 10, &name, BODY_PX, pal.ink);

            let action = command_summary(cmd);
            let fitted = fit_text_px(&action, width - 28, SMALL_PX, false);
            canvas.text_sized(x + 14, y + 34, &fitted, SMALL_PX, false, pal.muted);
        }

        if self.list_has_pagination() {
            let pag_y = LIST_TOP + self.list_visible_count() as u32 * ROW_STEP + 8;
            let page = self.offset / PAGE_SIZE + 1;
            let total_pages = self.cfg.custom_commands.len().div_ceil(PAGE_SIZE);
            let label = format!("Page {page} of {total_pages}");
            let w = measure_text(&label, SMALL_PX, false);
            canvas.text_sized(
                LEFT + CONTENT_W.saturating_sub(w) / 2,
                pag_y,
                &label,
                SMALL_PX,
                false,
                pal.muted,
            );
        }
    }

    fn paint_edit(
        &self,
        canvas: &mut Canvas,
        draft: &Draft,
        buttons: &[Button],
        editor: &mut TextEdit,
        window_focused: bool,
        caret_visible: bool,
    ) {
        let pal = canvas.palette();
        canvas.text_sized(LEFT, 88, "Type", BODY_PX, false, pal.ink);

        for button in buttons {
            let Control::Field(field) = button.control else {
                continue;
            };
            let [x, y, width, height] = button.bounds;
            let active = self.focus == Control::Field(field);
            let hovered = self.hovered == Some(Control::Field(field));
            canvas.text_sized(LEFT, y + 8, field.label(), BODY_PX, false, pal.ink);
            canvas.card(
                [x, y, width, height],
                6,
                if active {
                    pal.focus
                } else if hovered {
                    pal.border_strong
                } else {
                    pal.border
                },
                pal.surface,
            );
            let raw = draft.field_value(field);
            let cols = field.columns();
            if raw.is_empty() {
                let ph = fit_text_px(field.placeholder(), width - 20, BODY_PX, false);
                canvas.text_sized(x + 10, y + 8, &ph, BODY_PX, false, pal.muted);
                if active && window_focused && caret_visible && !self.testing && !self.saving {
                    canvas.rect(x + 10, y + 7, 1, 20, pal.focus);
                }
            } else {
                let mut inactive = TextEdit::at_end(raw);
                let active_editor = if active { &mut *editor } else { &mut inactive };
                let (visible, caret) = active_editor.visible(raw, cols, false);
                let max_text_w = width.saturating_sub(20);
                if active && window_focused && active_editor.selected {
                    let sel_w = measure_text(&visible, BODY_PX, false).min(max_text_w);
                    canvas.rect(x + 10, y + 7, sel_w, 20, pal.selection);
                }
                let shown = fit_text_px(&visible, max_text_w, BODY_PX, false);
                canvas.text_sized(x + 10, y + 8, &shown, BODY_PX, false, pal.ink);
                if active
                    && window_focused
                    && caret_visible
                    && !self.testing
                    && !self.saving
                    && !active_editor.selected
                {
                    let prefix: String = visible.chars().take(caret as usize).collect();
                    let caret_x = x + 10 + measure_text_f32(&prefix, BODY_PX, false).round() as u32;
                    canvas.rect(caret_x.min(x + width - 8), y + 7, 1, 20, pal.focus);
                }
            }
        }

        match draft.kind {
            Kind::Program => {
                canvas.text_sized(
                    FIELD_X + TIMEOUT_W + 12,
                    274,
                    "1 to 300 seconds (default 30)",
                    SMALL_PX,
                    false,
                    pal.muted,
                );
            }
            Kind::Keys => {
                canvas.text_sized(
                    FIELD_X,
                    214,
                    "Modifiers: Ctrl, Shift, Alt/Option, Cmd/Win + key",
                    SMALL_PX,
                    false,
                    pal.muted,
                );
            }
            Kind::Url => {}
        }

        let expose_y = Self::edit_expose_top(draft.kind);
        canvas.text_sized(LEFT, expose_y + 8, "Expose to HA", BODY_PX, false, pal.ink);
        canvas.text_sized(
            FIELD_X + TOGGLE_W + 12,
            expose_y + 9,
            "Publish as an MQTT button in Home Assistant",
            SMALL_PX,
            false,
            pal.muted,
        );
    }
}

pub(super) fn command_kind_label(cmd: &CustomCommand) -> &'static str {
    Kind::for_command(cmd).pill_label()
}

pub(super) fn command_summary(cmd: &CustomCommand) -> String {
    if let Some(url) = &cmd.url {
        return url.clone();
    }
    if let Some(keys) = &cmd.keys {
        return keys.clone();
    }
    if let Some(program) = &cmd.program {
        if cmd.args.is_empty() {
            return program.clone();
        }
        return format!("{program} {}", join_args(&cmd.args));
    }
    String::new()
}

pub(super) fn slugify_id(name: &str) -> String {
    let mut out = String::new();
    let mut prev_underscore = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

fn unique_id(name: &str, existing: &[CustomCommand], ignore_index: Option<usize>) -> String {
    let base = {
        let slug = slugify_id(name);
        if slug.is_empty() {
            "command".to_owned()
        } else {
            slug
        }
    };
    let taken = |candidate: &str| {
        existing
            .iter()
            .enumerate()
            .any(|(i, cmd)| Some(i) != ignore_index && cmd.id == candidate)
    };
    if !taken(&base) {
        return base;
    }
    for n in 2u32.. {
        let suffix = format!("_{n}");
        let mut prefix = base[..base.len().min(48 - suffix.len())].trim_end_matches('_');
        if prefix.is_empty() {
            prefix = "command";
        }
        let candidate = format!("{prefix}{suffix}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

pub(super) fn split_args(raw: &str) -> Result<Vec<String>> {
    #[derive(Clone, Copy)]
    enum Quote {
        Single,
        Double,
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<Quote> = None;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(Quote::Single) => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some(Quote::Double) => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\')
                    {
                        current.push(chars.next().unwrap());
                    } else {
                        current.push('\\');
                    }
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                c if c.is_whitespace() => {
                    if in_token {
                        out.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '\'' => {
                    quote = Some(Quote::Single);
                    in_token = true;
                }
                '"' => {
                    quote = Some(Quote::Double);
                    in_token = true;
                }
                '\\' if cfg!(not(windows)) => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        current.push('\\');
                    }
                }
                _ => {
                    in_token = true;
                    current.push(ch);
                }
            },
        }
    }
    ensure!(quote.is_none(), "Unclosed quote in arguments.");
    if in_token {
        out.push(current);
    }
    Ok(out)
}

pub(super) fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if arg.is_empty()
                || arg
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\''))
            {
                let escaped = arg.replace('\\', r"\\").replace('"', r#"\""#);
                format!("\"{escaped}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugifies_names_into_valid_ids() {
        assert_eq!(slugify_id("Open Home Assistant"), "open_home_assistant");
        assert_eq!(slugify_id("  Toggle Discord Mute! "), "toggle_discord_mute");
        assert_eq!(slugify_id("Run Backup #2"), "run_backup_2");
        assert_eq!(slugify_id("!!!"), "");
        assert_eq!(slugify_id(&"a".repeat(80)).len(), 48);
    }

    #[test]
    fn splits_and_joins_quoted_arguments() {
        let parsed =
            split_args(r#"-e "display notification \"Hi\" with title \"HexaAgent\"" --quick"#)
                .unwrap();
        assert_eq!(
            parsed,
            vec![
                "-e",
                r#"display notification "Hi" with title "HexaAgent""#,
                "--quick"
            ]
        );
        let rejoined = join_args(&parsed);
        assert_eq!(split_args(&rejoined).unwrap(), parsed);
        assert!(split_args("--flag \"unterminated").is_err());
        assert_eq!(split_args("   ").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn draft_validates_all_kinds_and_auto_generates_unique_ids() {
        let existing = vec![CustomCommand {
            id: "open_ha".into(),
            name: "Open HA".into(),
            icon: None,
            enabled: true,
            url: Some("https://homeassistant.local:8123".into()),
            program: None,
            args: Vec::new(),
            working_dir: None,
            keys: None,
            timeout_secs: None,
        }];

        let mut dup = Draft::new_empty();
        dup.kind = Kind::Url;
        dup.name = "Open HA".into();
        dup.url = "https://example.com".into();
        assert_eq!(dup.build(&existing).unwrap().id, "open_ha_2");

        let mut sym = Draft::new_empty();
        sym.kind = Kind::Url;
        sym.name = "!!!".into();
        sym.url = "https://example.com".into();
        assert_eq!(sym.build(&existing).unwrap().id, "command");

        let mut edited = Draft::from_command(0, &existing[0]);
        edited.name = "Renamed HA".into();
        assert_eq!(edited.build(&existing).unwrap().id, "open_ha");

        let mut bad_keys = Draft::new_empty();
        bad_keys.kind = Kind::Keys;
        bad_keys.name = "Bad Keys".into();
        bad_keys.keys = "Ctrl+BogusKey".into();
        assert!(bad_keys.build(&existing).is_err());

        let mut good_keys = bad_keys;
        good_keys.keys = "Cmd+Shift+M".into();
        let cmd = good_keys.build(&existing).unwrap();
        assert_eq!(cmd.id, "bad_keys");
        assert_eq!(cmd.keys.as_deref(), Some("Cmd+Shift+M"));
        assert!(cmd.enabled);

        let mut prog = Draft::new_empty();
        prog.kind = Kind::Program;
        prog.name = "Test Notify".into();
        prog.program = "/usr/bin/osascript".into();
        prog.args = r#"-e "beep""#.into();
        prog.timeout = "15".into();
        let cmd = prog.build(&existing).unwrap();
        assert_eq!(cmd.id, "test_notify");
        assert_eq!(cmd.program.as_deref(), Some("/usr/bin/osascript"));
        assert_eq!(cmd.args, vec!["-e", "beep"]);
        assert_eq!(cmd.timeout_secs, Some(15));
    }

    #[test]
    fn renders_list_and_edit_modes_at_hidpi_without_overflow() {
        let mut cfg = Config {
            host: "192.168.1.10".into(),
            node: "mac".into(),
            ..Config::default()
        };

        let snap_dir = std::env::var_os("HEXA_SNAPSHOT_DIR").map(PathBuf::from);

        // 1. Empty list
        let empty = Layout {
            cfg: &cfg,
            mode: &Mode::List,
            selected: None,
            confirm_remove: None,
            offset: 0,
            focus: Control::Add,
            hovered: None,
            pressed: None,
            testing: false,
            saving: false,
            message: "",
            message_tone: MessageTone::Muted,
        };
        let mut canvas = Canvas::new(W, empty.height(), palette::BACKGROUND);
        let mut editor = TextEdit::default();
        empty.paint(
            &mut canvas,
            &mut editor,
            true,
            true,
            W * 2,
            empty.height() * 2,
        );
        super::super::dialog_canvas::write_snapshot_png(
            &canvas,
            (W * 2, empty.height() * 2),
            snap_dir.as_deref(),
            "commands_list_empty",
        );

        // 2. Populated list
        cfg.custom_commands = vec![
            CustomCommand {
                id: "test_notify".into(),
                name: "Test Notification".into(),
                icon: None,
                enabled: true,
                url: None,
                program: Some("/usr/bin/osascript".into()),
                args: vec!["-e".into(), r#"display notification "Works""#.into()],
                working_dir: None,
                keys: None,
                timeout_secs: Some(10),
            },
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
                id: "mute_discord".into(),
                name: "Toggle Discord Mute".into(),
                icon: None,
                enabled: false,
                url: None,
                program: None,
                args: Vec::new(),
                working_dir: None,
                keys: Some("Cmd+Shift+M".into()),
                timeout_secs: None,
            },
        ];
        let populated = Layout {
            cfg: &cfg,
            mode: &Mode::List,
            selected: Some(0),
            confirm_remove: None,
            offset: 0,
            focus: Control::Row(0),
            hovered: None,
            pressed: None,
            testing: false,
            saving: false,
            message: "Test succeeded: 'Test Notification'.",
            message_tone: MessageTone::Success,
        };
        let mut canvas = Canvas::new(W, populated.height(), palette::BACKGROUND);
        populated.paint(
            &mut canvas,
            &mut editor,
            true,
            true,
            W * 2,
            populated.height() * 2,
        );
        super::super::dialog_canvas::write_snapshot_png(
            &canvas,
            (W * 2, populated.height() * 2),
            snap_dir.as_deref(),
            "commands_list_populated",
        );

        // 3. Edit Program
        let edit_prog = Mode::Edit(Box::new(Draft::from_command(0, &cfg.custom_commands[0])));
        let layout_prog = Layout {
            cfg: &cfg,
            mode: &edit_prog,
            selected: Some(0),
            confirm_remove: None,
            offset: 0,
            focus: Control::Field(Field::Program),
            hovered: None,
            pressed: None,
            testing: false,
            saving: false,
            message: "",
            message_tone: MessageTone::Muted,
        };
        let mut canvas = Canvas::new(W, layout_prog.height(), palette::BACKGROUND);
        let mut prog_editor = TextEdit::at_end("/usr/bin/osascript");
        layout_prog.paint(
            &mut canvas,
            &mut prog_editor,
            true,
            true,
            W * 2,
            layout_prog.height() * 2,
        );
        super::super::dialog_canvas::write_snapshot_png(
            &canvas,
            (W * 2, layout_prog.height() * 2),
            snap_dir.as_deref(),
            "commands_edit_program",
        );

        // 4. Edit URL
        let edit_url = Mode::Edit(Box::new(Draft::from_command(1, &cfg.custom_commands[1])));
        let layout_url = Layout {
            cfg: &cfg,
            mode: &edit_url,
            selected: Some(1),
            confirm_remove: None,
            offset: 0,
            focus: Control::Field(Field::Url),
            hovered: None,
            pressed: None,
            testing: false,
            saving: false,
            message: "",
            message_tone: MessageTone::Muted,
        };
        let mut canvas = Canvas::new(W, layout_url.height(), palette::BACKGROUND);
        let mut url_editor = TextEdit::at_end("https://homeassistant.local:8123");
        layout_url.paint(
            &mut canvas,
            &mut url_editor,
            true,
            true,
            W * 2,
            layout_url.height() * 2,
        );
        super::super::dialog_canvas::write_snapshot_png(
            &canvas,
            (W * 2, layout_url.height() * 2),
            snap_dir.as_deref(),
            "commands_edit_url",
        );

        // 5. Edit Keys
        let edit_keys = Mode::Edit(Box::new(Draft::from_command(2, &cfg.custom_commands[2])));
        let layout_keys = Layout {
            cfg: &cfg,
            mode: &edit_keys,
            selected: Some(2),
            confirm_remove: None,
            offset: 0,
            focus: Control::Field(Field::Keys),
            hovered: None,
            pressed: None,
            testing: false,
            saving: false,
            message: "Test succeeded: 'Toggle Discord Mute'.",
            message_tone: MessageTone::Success,
        };
        let mut canvas = Canvas::new(W, layout_keys.height(), palette::BACKGROUND);
        let mut keys_editor = TextEdit::at_end("Cmd+Shift+M");
        layout_keys.paint(
            &mut canvas,
            &mut keys_editor,
            true,
            true,
            W * 2,
            layout_keys.height() * 2,
        );
        super::super::dialog_canvas::write_snapshot_png(
            &canvas,
            (W * 2, layout_keys.height() * 2),
            snap_dir.as_deref(),
            "commands_edit_keys",
        );
    }
}
