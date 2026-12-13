//! Focused, temporary shortcut recorder. No global key capture or audio access.
use super::dialog_canvas::{
    ButtonKind, Canvas, ControlState, SMALL_PX, ThemeMode, hit_test, logical_cursor, palette,
};
use anyhow::{Result, anyhow};
use std::{num::NonZeroU32, rc::Rc};
use tao::{
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::EventLoopWindowTarget,
    keyboard::{KeyCode, ModifiersState},
    window::{CursorIcon, Window},
};

pub const WIDTH: u32 = 560;
pub const HEIGHT: u32 = 224;
const SUPER_LABEL: &str = if cfg!(target_os = "macos") {
    "Cmd"
} else {
    "Super"
};
const SHORTCUT_EXAMPLE: &str = if cfg!(target_os = "macos") {
    "Cmd+F6"
} else {
    "Ctrl+F6"
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Save,
    Cancel,
    Paste,
}

pub struct Recorder {
    // Drop the surface before its window.
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    pub window: Rc<Window>,
    modifiers: ModifiersState,
    pub candidate: Option<String>,
    focused: bool,
    hovered: Option<Choice>,
    pressed: Option<Choice>,
    cursor: (f64, f64),
    message: String,
    current: String,
    canvas: Canvas,
    theme_mode: ThemeMode,
}
impl Recorder {
    pub fn new<T: 'static>(
        target: &EventLoopWindowTarget<T>,
        current: &str,
        title: &str,
        theme_mode: ThemeMode,
    ) -> Result<Self> {
        let builder = super::dialog_canvas::dialog_window(title, WIDTH, HEIGHT, theme_mode);
        let window = Rc::new(builder.build(target)?);
        super::dialog_canvas::center_window(&window);
        let context = softbuffer::Context::new(window.clone())
            .map_err(|e| anyhow!("Recorder display: {e}"))?;
        let surface = softbuffer::Surface::new(&context, window.clone())
            .map_err(|e| anyhow!("Recorder surface: {e}"))?;
        let mut canvas = Canvas::new(WIDTH, HEIGHT, palette::BACKGROUND);
        canvas.set_theme(theme_mode.resolve(window.theme()));
        let out = Self {
            surface,
            window,
            modifiers: ModifiersState::empty(),
            candidate: None,
            focused: false,
            hovered: None,
            pressed: None,
            cursor: (0.0, 0.0),
            message: format!("Press a chord like {SHORTCUT_EXAMPLE}, or use Paste."),
            current: if current.is_empty() {
                "Disabled".into()
            } else {
                current.into()
            },
            canvas,
            theme_mode,
        };
        out.window.set_always_on_top(true);
        super::dialog_canvas::focus_window(&out.window);
        Ok(out)
    }
    pub fn set_message(&mut self, msg: &str) {
        self.message = msg.into();
        self.window.request_redraw();
    }
    pub(super) fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn record(&mut self, binding: String) {
        self.candidate = Some(binding);
        self.set_message("Press Enter or click Save to apply.");
    }
    pub fn paste(&mut self) {
        let clipboard = arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text());
        let Ok(text) = clipboard else {
            self.candidate = None;
            self.set_message("Clipboard has no shortcut text.");
            return;
        };
        let binding = text.trim();
        if binding.len() > 60
            || binding
                .bytes()
                .any(|byte| byte.is_ascii_control() || !byte.is_ascii())
        {
            self.candidate = None;
            self.set_message(&format!("Paste a shortcut such as {SHORTCUT_EXAMPLE}."));
            return;
        }
        if let Err(error) = crate::shortcut_config::parse_native(binding) {
            self.candidate = None;
            self.set_message(&error.to_string());
            return;
        }
        self.record(binding.to_owned());
    }
    fn hit_at(&self) -> Option<Choice> {
        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return None;
        }
        let (x, y) = logical_cursor(self.cursor, size, WIDTH, HEIGHT);
        if hit_test([196, 174, 104, 36], x, y) {
            return Some(Choice::Paste);
        }
        if hit_test([310, 174, 104, 36], x, y) {
            return Some(Choice::Cancel);
        }
        if self.candidate.is_some() && hit_test([428, 174, 112, 36], x, y) {
            return Some(Choice::Save);
        }
        None
    }

    pub(super) fn input(&mut self, event: WindowEvent<'_>) -> Option<Choice> {
        match event {
            WindowEvent::CloseRequested => Some(Choice::Cancel),
            WindowEvent::ThemeChanged(theme) => {
                self.canvas.set_theme(self.theme_mode.resolve(theme));
                self.window.request_redraw();
                None
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                if !focused {
                    self.modifiers = ModifiersState::empty();
                    self.pressed = None;
                }
                None
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods;
                None
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } if self.focused
                && !is_synthetic
                && !event.repeat
                && event.state == ElementState::Pressed =>
            {
                self.key(event.physical_key)
            }
            WindowEvent::CursorLeft { .. } => {
                if self.hovered.take().is_some() || self.pressed.take().is_some() {
                    self.window.set_cursor_icon(CursorIcon::Default);
                    self.window.request_redraw();
                }
                None
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x, position.y);
                let next = self.hit_at();
                if next != self.hovered {
                    self.hovered = next;
                    self.window.set_cursor_icon(if next.is_some() {
                        CursorIcon::Hand
                    } else {
                        CursorIcon::Default
                    });
                    self.window.request_redraw();
                }
                None
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                self.pressed = self.hit_at();
                if self.pressed.is_some() {
                    self.window.request_redraw();
                }
                None
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                let was_pressed = self.pressed.take();
                let res = self.hit_at();
                if res.is_none() && was_pressed.is_some() {
                    self.window.request_redraw();
                }
                res
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Right,
                ..
            } => {
                let size = self.window.inner_size();
                if size.width > 0 && size.height > 0 {
                    let (x, y) = logical_cursor(self.cursor, size, WIDTH, HEIGHT);
                    if hit_test([20, 66, 520, 54], x, y) {
                        return Some(Choice::Paste);
                    }
                }
                None
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.window.request_redraw();
                None
            }
            _ => None,
        }
    }

    fn key(&mut self, key: KeyCode) -> Option<Choice> {
        if self.modifiers.is_empty() {
            if key == KeyCode::Escape {
                return Some(Choice::Cancel);
            }
            if key == KeyCode::Enter || key == KeyCode::NumpadEnter {
                if self.candidate.is_some() {
                    return Some(Choice::Save);
                }
                return None;
            }
        }
        match binding_for(key, self.modifiers) {
            Ok(Some(binding)) => self.record(binding),
            Ok(None) => {} // A modifier alone is not a shortcut.
            Err(error) => {
                self.candidate = None;
                self.set_message(&error.to_string());
            }
        }
        None
    }
    pub fn draw(&mut self) -> Result<()> {
        let size = self.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        self.surface
            .resize(w, h)
            .map_err(|e| anyhow!("Recorder resize: {e}"))?;
        let mut buf = self
            .surface
            .buffer_mut()
            .map_err(|e| anyhow!("Recorder buffer: {e}"))?;
        paint_recorder(
            &mut self.canvas,
            &self.current,
            self.candidate.as_deref(),
            &self.message,
            self.hovered,
            self.pressed,
            w.get(),
            h.get(),
        );
        self.canvas.copy_scaled_to(&mut buf, w.get(), h.get());
        self.canvas.release_pixels();
        buf.present()
            .map_err(|e| anyhow!("Recorder present: {e}"))?;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_recorder(
    canvas: &mut Canvas,
    current: &str,
    candidate: Option<&str>,
    message: &str,
    hovered: Option<Choice>,
    pressed: Option<Choice>,
    physical_w: u32,
    physical_h: u32,
) {
    let pal = canvas.palette();
    canvas.resize_surface(WIDTH, HEIGHT, physical_w, physical_h);
    canvas.clear_background();
    canvas.text(20, 16, "Record a global shortcut", 2, pal.ink);
    canvas.text_sized(
        20,
        45,
        &format!("Current: {current}"),
        SMALL_PX,
        false,
        pal.muted,
    );
    canvas.card(
        [20, 66, 520, 54],
        8,
        if candidate.is_some() {
            pal.focus
        } else {
            pal.border
        },
        pal.surface,
    );
    let value = candidate.unwrap_or("Press shortcut...");
    let text_color = if candidate.is_some() {
        pal.ink
    } else {
        pal.muted
    };
    canvas.text_sized(34, 81, value, 18.0, candidate.is_some(), text_color);
    let mut line = String::new();
    let mut y = 128;
    for word in message.split_whitespace() {
        if !line.is_empty() && line.len() + word.len() + 1 > 64 {
            canvas.text_sized(20, y, &line, SMALL_PX, false, pal.muted);
            y += 18;
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    canvas.text_sized(20, y, &line, SMALL_PX, false, pal.muted);
    canvas.footer_divider(20, WIDTH - 20, 164);
    canvas.text_sized(20, 184, "Esc to cancel", SMALL_PX, false, pal.muted);
    canvas.button_styled(
        [196, 174, 104, 36],
        "Paste",
        ButtonKind::Secondary,
        ControlState {
            hovered: hovered == Some(Choice::Paste),
            pressed: pressed == Some(Choice::Paste),
            focused: false,
            disabled: false,
        },
    );
    canvas.button_styled(
        [310, 174, 104, 36],
        "Cancel",
        ButtonKind::Secondary,
        ControlState {
            hovered: hovered == Some(Choice::Cancel),
            pressed: pressed == Some(Choice::Cancel),
            focused: false,
            disabled: false,
        },
    );
    canvas.button_styled(
        [428, 174, 112, 36],
        "Save",
        ButtonKind::Primary,
        ControlState {
            hovered: hovered == Some(Choice::Save),
            pressed: pressed == Some(Choice::Save),
            focused: false,
            disabled: candidate.is_none(),
        },
    );
}
// Both libraries use physical key names derived from UI Events KeyboardEvent.code.
// Validate via the same parser used to register, not a separate key lookup table.
fn binding_for(key: KeyCode, mods: ModifiersState) -> Result<Option<String>> {
    let raw = format!("{key:?}");
    if matches!(
        raw.as_str(),
        "ControlLeft"
            | "ControlRight"
            | "ShiftLeft"
            | "ShiftRight"
            | "AltLeft"
            | "AltRight"
            | "SuperLeft"
            | "SuperRight"
            | "MetaLeft"
            | "MetaRight"
            | "Fn"
            | "FnLock"
    ) {
        return Ok(None);
    }
    let key_name = raw
        .strip_prefix("Key")
        .or_else(|| raw.strip_prefix("Digit"))
        .filter(|v| v.len() == 1)
        .unwrap_or(&raw);
    let mut parts = Vec::new();
    if mods.control_key() {
        parts.push("Ctrl");
    }
    if mods.alt_key() {
        parts.push("Alt");
    }
    if mods.shift_key() {
        parts.push("Shift");
    }
    if mods.super_key() {
        parts.push(SUPER_LABEL);
    }
    parts.push(key_name);
    let binding = parts.join("+");
    crate::shortcut_config::parse_native(&binding)?;
    Ok(Some(binding))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_one_modifier_with_a_function_or_letter_key() {
        let shortcut = binding_for(KeyCode::F5, ModifiersState::SUPER)
            .unwrap()
            .unwrap();
        assert_eq!(shortcut, format!("{SUPER_LABEL}+F5"));
        assert_eq!(
            crate::shortcut_config::parse_native(&shortcut).unwrap(),
            crate::shortcut_config::parse_native("Cmd + F5").unwrap()
        );
        assert_eq!(
            binding_for(KeyCode::KeyM, ModifiersState::CONTROL)
                .unwrap()
                .as_deref(),
            Some("Ctrl+M")
        );
    }
    #[test]
    fn records_combinations() {
        assert_eq!(
            binding_for(
                KeyCode::KeyM,
                ModifiersState::CONTROL | ModifiersState::SHIFT
            )
            .unwrap()
            .as_deref(),
            Some("Ctrl+Shift+M")
        );
        assert_eq!(
            binding_for(KeyCode::F9, ModifiersState::empty())
                .unwrap()
                .as_deref(),
            Some("F9")
        );
        assert_eq!(
            binding_for(KeyCode::Digit3, ModifiersState::ALT | ModifiersState::SUPER)
                .unwrap()
                .unwrap(),
            format!("Alt+{SUPER_LABEL}+3")
        );
        assert!(binding_for(KeyCode::KeyA, ModifiersState::empty()).is_err());
        assert!(crate::shortcut_config::parse_native("Ctrl+MediaPlayPause").is_err());
        assert!(
            binding_for(KeyCode::ShiftLeft, ModifiersState::SHIFT)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn renders_recorder_snapshots_at_hidpi() {
        use super::super::dialog_canvas::Palette;
        let snap_dir = std::env::var_os("HEXA_SNAPSHOT_DIR").map(std::path::PathBuf::from);
        let cases = [
            (
                "recorder_empty",
                Palette::LIGHT,
                "Disabled",
                None,
                "Press a chord like Cmd+F6, or use Paste.",
            ),
            (
                "recorder_recorded_dark",
                Palette::DARK,
                "Cmd+Shift+M",
                Some("Cmd+F6"),
                "Press Enter or click Save to apply.",
            ),
        ];
        for (name, pal, current, candidate, msg) in cases {
            let mut canvas = Canvas::new(WIDTH, HEIGHT, pal.background);
            canvas.set_palette(pal);
            paint_recorder(
                &mut canvas,
                current,
                candidate,
                msg,
                None,
                None,
                WIDTH * 2,
                HEIGHT * 2,
            );
            super::super::dialog_canvas::write_snapshot_png(
                &canvas,
                (WIDTH * 2, HEIGHT * 2),
                snap_dir.as_deref(),
                name,
            );
        }
    }
}
