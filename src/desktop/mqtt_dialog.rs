//! Temporary MQTT editor using the same lightweight renderer as the shortcut recorder.
use super::dialog_canvas::{
    BODY_PX, BadgeTone, ButtonKind, Canvas, CaretBlink, ControlState, SMALL_PX, TOGGLE_W, TextEdit,
    ThemeMode, column_at_px, hit_test, logical_cursor, measure_text, measure_text_f32, palette,
};
use crate::mqtt_config::{Config, Entity, EntityCategory};
use anyhow::{Result, anyhow};
use std::{num::NonZeroU32, path::PathBuf, rc::Rc, time::Instant};
use tao::{
    event::{ElementState, KeyEvent, MouseButton, WindowEvent},
    event_loop::EventLoopWindowTarget,
    keyboard::{KeyCode, ModifiersState},
    window::{CursorIcon, Window},
};
const W: u32 = 616;
const FIELD_COLUMNS: usize = 47;
const LABELS: [&str; 6] = [
    "Broker address",
    "Port",
    "Username",
    "Password",
    "Wake MAC",
    "Send every (seconds)",
];
const TOGGLES: [&str; 8] = [
    "Use TLS",
    "Remote lock",
    "Remote sleep",
    "Remote display off",
    "Remote restart",
    "Remote shutdown",
    "Wake on LAN",
    "Combined power switch",
];
const POWER_TOGGLE_COUNT: u32 = (TOGGLES.len() - 1) as u32;
const POWER_WAKE_MAC_TOP: u32 = 83 + POWER_TOGGLE_COUNT * 44 + 8;
const WAKE_MAC: usize = 4;
const INTERVAL: usize = 5;
const TLS: usize = LABELS.len();
const CANCEL: usize = TLS + TOGGLES.len();
const SAVE: usize = CANCEL + 1;
const SHOW_PASSWORD: usize = SAVE + 1;
const ENTITY_START: usize = SHOW_PASSWORD + 1;
const ENTITY_TOP: u32 = 78;
const ENTITY_HEIGHT: u32 = 40;
const CHIP_TEMPERATURE_LABEL: &str = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    "Chip die temperature"
} else {
    "Chipset temperature"
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Group {
    MicCamera,
    SoundMedia,
    Activity,
    SystemHealth,
}

impl Group {
    pub const ALL: [Self; 4] = [
        Self::MicCamera,
        Self::SoundMedia,
        Self::Activity,
        Self::SystemHealth,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::MicCamera => "Microphone & camera",
            Self::SoundMedia => "Sound & media",
            Self::Activity => "Activity & presence",
            Self::SystemHealth => "System health",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::MicCamera => "Control your mic and report active mic or camera apps.",
            Self::SoundMedia => "Control speaker volume, mute, playback keys, and media status.",
            Self::Activity => {
                "Share lock state, idle time, active app, network info, and HA notifications."
            }
            Self::SystemHealth => "Battery & lid sensors plus diagnostic hardware readings.",
        }
    }

    pub fn entities(self) -> &'static [(Entity, &'static str)] {
        match self {
            Self::MicCamera => &[
                (Entity::Microphone, "Microphone switch"),
                (Entity::MicrophoneUse, "Microphone use (shares app names)"),
                (Entity::CameraUse, "Camera use (shares app names)"),
            ],
            Self::SoundMedia => &[
                (Entity::SpeakerMute, "Speaker mute"),
                (Entity::SpeakerVolume, "Speaker volume"),
                (Entity::PlayPause, "Play / pause"),
                (Entity::PreviousTrack, "Previous track"),
                (Entity::NextTrack, "Next track"),
                (Entity::MediaPlayer, "Media player"),
            ],
            Self::Activity => &[
                (Entity::Session, "Desktop session & lock state"),
                (Entity::UserIdle, "User idle & last active"),
                (Entity::ActiveWindow, "Active application"),
                (Entity::ActiveWindowTitle, "Active window title"),
                (Entity::Network, "Network & Wi-Fi sensors"),
                (Entity::Notifications, "Desktop notifications from HA"),
            ],
            Self::SystemHealth => &[
                (Entity::Battery, "Battery percentage"),
                (Entity::AcPower, "AC power & charging"),
                (Entity::LidState, "Laptop lid state"),
                (Entity::CpuUsage, "CPU usage"),
                (Entity::CpuTemperature, "CPU temperature"),
                (Entity::GpuUsage, "GPU usage"),
                (Entity::GpuTemperature, "GPU temperature"),
                (Entity::ChipTemperature, CHIP_TEMPERATURE_LABEL),
                (Entity::RamUsage, "RAM usage"),
                (Entity::DiskUsage, "System disk usage"),
            ],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Broker,
    Power,
    Entities(Group),
}

impl Page {
    fn fields(self) -> std::ops::Range<usize> {
        match self {
            Self::Broker => 0..WAKE_MAC,
            Self::Power => WAKE_MAC..INTERVAL,
            Self::Entities(Group::SystemHealth) => INTERVAL..LABELS.len(),
            Self::Entities(_) => 0..0,
        }
    }

    fn toggles(self) -> std::ops::Range<usize> {
        match self {
            Self::Broker => 0..1,
            Self::Power => 1..TOGGLES.len(),
            Self::Entities(_) => 0..0,
        }
    }

    fn focus_order(self) -> Vec<usize> {
        match self {
            Self::Broker => vec![0, 1, 2, 3, SHOW_PASSWORD, TLS, CANCEL, SAVE],
            Self::Power => (TLS + 1..TLS + TOGGLES.len())
                .chain([WAKE_MAC, CANCEL, SAVE])
                .collect(),
            Self::Entities(group) => (ENTITY_START..ENTITY_START + group.entities().len())
                .chain(self.fields())
                .chain([CANCEL, SAVE])
                .collect(),
        }
    }

    fn entities(self) -> &'static [(Entity, &'static str)] {
        match self {
            Self::Entities(group) => group.entities(),
            _ => &[],
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Broker => "MQTT broker",
            Self::Power => "Computer power",
            Self::Entities(group) => group.title(),
        }
    }

    fn field_top(self, index: usize) -> u32 {
        match index {
            WAKE_MAC => POWER_WAKE_MAC_TOP,
            INTERVAL => ENTITY_TOP + self.entities().len() as u32 * ENTITY_HEIGHT + 9,
            _ => 83 + index as u32 * 46,
        }
    }

    fn action_top(self) -> u32 {
        match self {
            Self::Broker => 375,
            Self::Power => POWER_WAKE_MAC_TOP + 121,
            Self::Entities(group) => {
                ENTITY_TOP
                    + self.entities().len() as u32 * ENTITY_HEIGHT
                    + if group == Group::SystemHealth { 98 } else { 50 }
            }
        }
    }

    fn height(self) -> u32 {
        self.action_top() + 52
    }
}

fn toggle_top(index: usize) -> u32 {
    if index == 0 {
        275
    } else {
        83 + (index as u32 - 1) * 44
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Save,
    Cancel,
}
pub struct Dialog {
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    pub window: Rc<Window>,
    modifiers: ModifiersState,
    focused: bool,
    cursor: (f64, f64),
    fields: [String; LABELS.len()],
    tls: bool,
    tls_ca_file: Option<PathBuf>,
    saved: Config,
    remote_lock: Option<bool>,
    remote_sleep: Option<bool>,
    remote_display_off: Option<bool>,
    remote_restart: Option<bool>,
    remote_shutdown: Option<bool>,
    remote_wake: Option<bool>,
    mqtt_power_switch: bool,
    saved_remote: [bool; 5],
    #[cfg(target_os = "macos")]
    saved_media: [bool; Entity::MEDIA_KEY_CONTROLS.len()],
    saving: bool,
    canvas: Canvas,
    page: Page,
    active: usize,
    show_password: bool,
    hovered: Option<Hit>,
    pressed: Option<Hit>,
    editor: TextEdit,
    blink: CaretBlink,
    message: String,
    theme_mode: ThemeMode,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Field(usize),
    ShowPassword,
    Toggle(usize),
    Entity(usize),
    Cancel,
    Save,
}

impl Dialog {
    pub fn new<T: 'static>(
        target: &EventLoopWindowTarget<T>,
        cfg: Config,
        page: Page,
        theme_mode: ThemeMode,
    ) -> Result<Self> {
        let builder =
            super::dialog_canvas::dialog_window(page.title(), W, page.height(), theme_mode);
        let window = Rc::new(builder.build(target)?);
        super::dialog_canvas::center_window(&window);
        let context = softbuffer::Context::new(window.clone())
            .map_err(|e| anyhow!("MQTT settings display: {e}"))?;
        let surface = softbuffer::Surface::new(&context, window.clone())
            .map_err(|e| anyhow!("MQTT settings surface: {e}"))?;
        let mut canvas = Canvas::new(W, page.height(), palette::BACKGROUND);
        canvas.set_theme(theme_mode.resolve(window.theme()));
        let mut out = Self {
            surface,
            window,
            modifiers: ModifiersState::empty(),
            focused: false,
            cursor: (0.0, 0.0),
            fields: [
                cfg.host.clone(),
                cfg.port.to_string(),
                cfg.username.clone(),
                cfg.password.clone(),
                cfg.wake_mac.clone().unwrap_or_default(),
                cfg.metric_interval_secs.to_string(),
            ],
            tls: cfg.tls,
            tls_ca_file: cfg.tls_ca_file.clone(),
            remote_lock: cfg.remote_lock,
            remote_sleep: cfg.remote_sleep,
            remote_display_off: cfg.remote_display_off,
            remote_restart: cfg.remote_restart,
            remote_shutdown: cfg.remote_shutdown,
            remote_wake: cfg.remote_wake,
            mqtt_power_switch: cfg.mqtt_power_switch,
            saved_remote: [
                cfg.remote_lock == Some(true),
                cfg.remote_shutdown == Some(true),
                cfg.remote_sleep == Some(true),
                cfg.remote_restart == Some(true),
                cfg.remote_display_off == Some(true),
            ],
            #[cfg(target_os = "macos")]
            saved_media: Entity::MEDIA_KEY_CONTROLS.map(|entity| cfg.exposes(entity)),
            saving: false,
            saved: cfg,
            canvas,
            page,
            active: page.focus_order()[0],
            show_password: false,
            hovered: None,
            pressed: None,
            editor: TextEdit::default(),
            blink: CaretBlink::default(),
            message: String::new(),
            theme_mode,
        };
        if out.active < LABELS.len() {
            out.editor = TextEdit::at_end(&out.fields[out.active]);
        }
        out.window.set_always_on_top(true);
        super::dialog_canvas::focus_window(&out.window);
        Ok(out)
    }
    pub fn config(&self) -> Result<Config> {
        if self.is_entity_picker() {
            let mut cfg = self.saved.clone();
            if self.page == Page::Entities(Group::SystemHealth) {
                cfg.metric_interval_secs = self.fields[INTERVAL]
                    .trim()
                    .parse()
                    .ok()
                    .filter(|value| {
                        (Config::MIN_METRIC_INTERVAL_SECS..=Config::MAX_METRIC_INTERVAL_SECS)
                            .contains(value)
                    })
                    .ok_or_else(|| anyhow!("Use an interval of 5 to 3600 seconds."))?;
            }
            cfg.validate()?;
            return Ok(cfg);
        }
        let cfg = Config {
            host: self.fields[0].trim().into(),
            port: self.fields[1]
                .trim()
                .parse()
                .map_err(|_| anyhow!("Port must be 1 to 65535"))?,
            username: self.fields[2].clone(),
            password: self.fields[3].clone(),
            tls: self.tls,
            remote_lock: self.remote_lock,
            remote_sleep: self.remote_sleep,
            remote_display_off: self.remote_display_off,
            remote_restart: self.remote_restart,
            remote_shutdown: self.remote_shutdown,
            remote_wake: self.remote_wake,
            mqtt_power_switch: self.mqtt_power_switch,
            wake_mac: Some(self.fields[WAKE_MAC].trim().to_owned()).filter(|mac| !mac.is_empty()),
            tls_ca_file: if self.tls {
                self.tls_ca_file.clone()
            } else {
                None
            },
            ..self.saved.clone()
        };
        cfg.validate()?;
        Ok(cfg)
    }
    pub fn message(&mut self, s: &str) {
        self.message = s.into();
        self.window.request_redraw();
    }
    pub fn needs_wake_mac(&self) -> bool {
        self.page == Page::Power && self.fields[WAKE_MAC].is_empty()
    }

    pub(super) fn is_entity_picker(&self) -> bool {
        matches!(self.page, Page::Entities(_))
    }

    pub fn detected_wake_mac(&mut self, mac: String) {
        if self.needs_wake_mac() && !self.saving {
            self.fields[WAKE_MAC] = mac;
            if self.active == WAKE_MAC {
                self.focus_field(WAKE_MAC);
            }
            self.window.request_redraw();
        }
    }

    pub fn set_saving(&mut self, saving: bool) {
        self.saving = saving;
        self.window.set_always_on_top(!saving);
        if saving {
            self.message("Checking permissions and Home Assistant setup...");
        }
    }
    pub(super) fn new_power_permissions(&self) -> super::power_permissions::Requests {
        super::power_permissions::Requests {
            lock: self.remote_lock == Some(true) && !self.saved_remote[0],
            shutdown: self.remote_shutdown == Some(true) && !self.saved_remote[1],
            sleep: self.remote_sleep == Some(true) && !self.saved_remote[2],
            restart: self.remote_restart == Some(true) && !self.saved_remote[3],
            display_off: self.remote_display_off == Some(true) && !self.saved_remote[4],
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn newly_enabled_media_keys(&self) -> bool {
        self.page == Page::Entities(Group::SoundMedia)
            && Entity::MEDIA_KEY_CONTROLS
                .into_iter()
                .zip(self.saved_media)
                .any(|(entity, was_exposed)| self.saved.exposes(entity) && !was_exposed)
    }

    fn focus_field(&mut self, n: usize) {
        self.active = n;
        self.editor = TextEdit::at_end(&self.fields[n]);
        self.blink.reset();
        self.window.request_redraw();
    }

    pub(super) fn caret_deadline(&mut self, now: Instant) -> Option<Instant> {
        let editing = self.focused && !self.saving && self.page.fields().contains(&self.active);
        let (deadline, redraw) = self.blink.advance(editing, now);
        if redraw {
            self.window.request_redraw();
        }
        deadline
    }

    fn set_entity(&mut self, enabled: Option<bool>) {
        if let Some(&(entity, _)) = self.page.entities().get(self.active - ENTITY_START) {
            self.saved
                .set_exposed(entity, enabled.unwrap_or(!self.saved.exposes(entity)));
            self.window.request_redraw();
        }
    }
    fn select_transport(&mut self, tls: bool) {
        if tls != self.tls {
            if self.fields[1].trim().parse::<u16>().ok() == Some(Config::default_port(self.tls)) {
                self.fields[1] = Config::default_port(tls).to_string();
            }
            self.tls = tls;
        }
    }
    fn set_toggle(&mut self, enabled: Option<bool>) {
        match self.active - LABELS.len() {
            0 => self.select_transport(enabled.unwrap_or(!self.tls)),
            1 => {
                self.remote_lock = Some(enabled.unwrap_or(!self.remote_lock.unwrap_or(false)));
            }
            2 => {
                self.remote_sleep = Some(enabled.unwrap_or(!self.remote_sleep.unwrap_or(false)));
            }
            3 => {
                self.remote_display_off =
                    Some(enabled.unwrap_or(!self.remote_display_off.unwrap_or(false)));
            }
            4 => {
                self.remote_restart =
                    Some(enabled.unwrap_or(!self.remote_restart.unwrap_or(false)));
            }
            5 => {
                self.remote_shutdown =
                    Some(enabled.unwrap_or(!self.remote_shutdown.unwrap_or(false)));
            }
            6 => {
                self.remote_wake = Some(enabled.unwrap_or(!self.remote_wake.unwrap_or(false)));
            }
            7 if self.can_combine_power() => {
                self.mqtt_power_switch = enabled.unwrap_or(!self.mqtt_power_switch);
            }
            7 => {}
            _ => unreachable!("toggle focus"),
        }
        self.mqtt_power_switch &= self.can_combine_power();
        self.window.request_redraw();
    }
    fn can_combine_power(&self) -> bool {
        self.remote_wake == Some(true) && self.remote_shutdown == Some(true)
    }
    fn hit_at(&self) -> Option<Hit> {
        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return None;
        }
        let (x, y) = logical_cursor(self.cursor, size, W, self.page.height());
        for n in self.page.fields() {
            let top = self.page.field_top(n);
            if n == 3 {
                if hit_test([198, top, 320, 34], x, y) {
                    return Some(Hit::Field(n));
                }
                if hit_test([526, top, 66, 34], x, y) {
                    return Some(Hit::ShowPassword);
                }
            } else if hit_test([198, top, 394, 34], x, y) {
                return Some(Hit::Field(n));
            }
        }
        for (n, _) in self.page.entities().iter().enumerate() {
            let top = ENTITY_TOP + n as u32 * ENTITY_HEIGHT;
            if hit_test([24, top, 568, 34], x, y) {
                return Some(Hit::Entity(n));
            }
        }
        for n in self.page.toggles() {
            if n == TOGGLES.len() - 1 && !self.can_combine_power() {
                continue;
            }
            let top = toggle_top(n);
            if hit_test([24, top, 568, 34], x, y) {
                return Some(Hit::Toggle(n));
            }
        }
        let action_top = self.page.action_top();
        if hit_test([336, action_top, 104, 36], x, y) {
            return Some(Hit::Cancel);
        }
        if !self.saving && hit_test([450, action_top, 142, 36], x, y) {
            return Some(Hit::Save);
        }
        None
    }

    pub(super) fn input(&mut self, event: WindowEvent<'_>) -> Option<Choice> {
        if self.saving
            && !matches!(
                event,
                WindowEvent::Focused(_)
                    | WindowEvent::ThemeChanged(_)
                    | WindowEvent::Resized(_)
                    | WindowEvent::ScaleFactorChanged { .. }
            )
        {
            return None;
        }
        match event {
            WindowEvent::CloseRequested => Some(Choice::Cancel),
            WindowEvent::ThemeChanged(theme) => {
                self.canvas.set_theme(self.theme_mode.resolve(theme));
                self.window.request_redraw();
                None
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                self.blink.reset();
                if !focused {
                    self.modifiers = ModifiersState::empty();
                    self.pressed = None;
                }
                self.window.request_redraw();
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
            } if self.focused && !is_synthetic && event.state == ElementState::Pressed => {
                self.key(&event)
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
                    self.window.set_cursor_icon(match next {
                        Some(Hit::Field(_)) => CursorIcon::Text,
                        Some(_) => CursorIcon::Hand,
                        None => CursorIcon::Default,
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
                let res = self.click();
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
                if let Some(Hit::Field(n)) = self.hit_at() {
                    self.place_cursor_in_field(n);
                    if let Err(message) = self.editor.paste(&mut self.fields[n], 4096) {
                        self.message(message);
                    }
                    self.blink.reset();
                    self.window.request_redraw();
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

    fn key(&mut self, event: &KeyEvent) -> Option<Choice> {
        let k = event.physical_key;
        match k {
            KeyCode::Escape => return Some(Choice::Cancel),
            KeyCode::Tab => {
                let can_combine = self.can_combine_power();
                let order: Vec<usize> = self
                    .page
                    .focus_order()
                    .into_iter()
                    .filter(|&control| control != TLS + TOGGLES.len() - 1 || can_combine)
                    .collect();
                let current = order
                    .iter()
                    .position(|&control| control == self.active)
                    .unwrap_or(0);
                let step = if self.modifiers.shift_key() {
                    order.len() - 1
                } else {
                    1
                };
                self.active = order[(current + step) % order.len()];
                if self.active < LABELS.len() {
                    self.focus_field(self.active);
                }
                self.window.request_redraw();
                return None;
            }
            _ => {}
        }
        let enter = matches!(k, KeyCode::Enter | KeyCode::NumpadEnter);
        if self.active >= ENTITY_START {
            match k {
                KeyCode::ArrowLeft => self.set_entity(Some(false)),
                KeyCode::ArrowRight => self.set_entity(Some(true)),
                KeyCode::Space | KeyCode::Enter | KeyCode::NumpadEnter if !event.repeat => {
                    self.set_entity(None);
                }
                _ => {}
            }
            return None;
        }
        if self.active >= CANCEL {
            if (k == KeyCode::Space || enter) && !event.repeat {
                match self.active {
                    CANCEL => return Some(Choice::Cancel),
                    SAVE => return Some(Choice::Save),
                    SHOW_PASSWORD => {
                        self.show_password = !self.show_password;
                        self.window.request_redraw();
                    }
                    _ => unreachable!("button focus"),
                }
            }
            return None;
        }
        if enter {
            return Some(Choice::Save);
        }
        if self.active >= LABELS.len() {
            match k {
                KeyCode::Space if !event.repeat => self.set_toggle(None),
                KeyCode::ArrowLeft => self.set_toggle(Some(false)),
                KeyCode::ArrowRight => self.set_toggle(Some(true)),
                _ => {}
            }
            return None;
        }
        let masked = self.active == 3 && !self.show_password;
        if let Err(message) = self.editor.key(
            &mut self.fields[self.active],
            event,
            self.modifiers,
            4096,
            masked,
        ) {
            self.message(message);
        }
        self.blink.reset();
        self.window.request_redraw();
        None
    }
    fn place_cursor_in_field(&mut self, n: usize) {
        let (x, _) = logical_cursor(self.cursor, self.window.inner_size(), W, self.page.height());
        if self.active != n {
            self.focus_field(n);
        }
        let masked = n == 3 && !self.show_password;
        let cols = if n == 3 { 36 } else { FIELD_COLUMNS };
        let (visible, _) = self.editor.visible(&self.fields[n], cols, masked);
        let column = column_at_px(&visible, (x - 208.0) as f32, BODY_PX);
        self.editor
            .place(self.fields[n].chars().count(), column, cols);
    }

    fn click(&mut self) -> Option<Choice> {
        let hit = self.hit_at()?;
        match hit {
            Hit::Field(n) => {
                self.place_cursor_in_field(n);
                self.blink.reset();
                self.window.request_redraw();
                None
            }
            Hit::ShowPassword => {
                self.active = SHOW_PASSWORD;
                self.show_password = !self.show_password;
                self.window.request_redraw();
                None
            }
            Hit::Entity(n) => {
                self.active = ENTITY_START + n;
                self.set_entity(None);
                None
            }
            Hit::Toggle(n) => {
                self.active = LABELS.len() + n;
                self.set_toggle(None);
                None
            }
            Hit::Cancel => Some(Choice::Cancel),
            Hit::Save => Some(Choice::Save),
        }
    }
    pub fn draw(&mut self) -> Result<()> {
        let size = self.window.inner_size();
        let can_combine = self.can_combine_power();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        self.surface
            .resize(w, h)
            .map_err(|e| anyhow!("MQTT settings resize: {e}"))?;
        let mut buf = self
            .surface
            .buffer_mut()
            .map_err(|e| anyhow!("MQTT settings buffer: {e}"))?;
        let enabled = [
            self.tls,
            self.remote_lock.unwrap_or(false),
            self.remote_sleep.unwrap_or(false),
            self.remote_display_off.unwrap_or(false),
            self.remote_restart.unwrap_or(false),
            self.remote_shutdown.unwrap_or(false),
            self.remote_wake.unwrap_or(false),
            self.mqtt_power_switch && can_combine,
        ];
        paint_mqtt(
            &mut self.canvas,
            &MqttPaintState {
                page: self.page,
                fields: &self.fields,
                enabled,
                can_combine,
                saved: &self.saved,
                active: self.active,
                focused: self.focused,
                caret_visible: self.blink.visible(),
                saving: self.saving,
                show_password: self.show_password,
                hovered: self.hovered,
                pressed: self.pressed,
                message: &self.message,
            },
            &mut self.editor,
            w.get(),
            h.get(),
        );
        self.canvas.copy_scaled_to(&mut buf, w.get(), h.get());
        self.canvas.release_pixels();
        buf.present()
            .map_err(|e| anyhow!("MQTT settings present: {e}"))?;
        Ok(())
    }
}

struct MqttPaintState<'a> {
    page: Page,
    fields: &'a [String; LABELS.len()],
    enabled: [bool; TOGGLES.len()],
    can_combine: bool,
    saved: &'a Config,
    active: usize,
    focused: bool,
    caret_visible: bool,
    saving: bool,
    show_password: bool,
    hovered: Option<Hit>,
    pressed: Option<Hit>,
    message: &'a str,
}

fn paint_mqtt(
    p: &mut Canvas,
    s: &MqttPaintState<'_>,
    active_editor: &mut TextEdit,
    physical_w: u32,
    physical_h: u32,
) {
    let pal = p.palette();
    p.resize_surface(W, s.page.height(), physical_w, physical_h);
    p.clear_background();
    let (heading, description) = match s.page {
        Page::Broker => (
            "MQTT broker",
            "Connect to the broker used by Home Assistant.",
        ),
        Page::Power => (
            "Power controls",
            "Choose which power controls Home Assistant can use.",
        ),
        Page::Entities(group) => (group.title(), group.description()),
    };
    p.text(24, 18, heading, 2, pal.ink);
    p.text_sized(24, 48, description, SMALL_PX, false, pal.muted);
    for n in s.page.fields() {
        let label = LABELS[n];
        let y = s.page.field_top(n);
        let active = n == s.active;
        let hovered = s.hovered == Some(Hit::Field(n));
        let field_w = if n == 3 { 320 } else { 394 };
        let cols = if n == 3 { 36 } else { FIELD_COLUMNS };
        let masked = n == 3 && !s.show_password;
        p.text_sized(24, y + 8, label, BODY_PX, false, pal.ink);
        p.card(
            [198, y, field_w, 34],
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
        let raw = &s.fields[n];
        let mut inactive = TextEdit::at_end(raw);
        let editor = if active {
            &mut *active_editor
        } else {
            &mut inactive
        };
        let (visible, caret) = editor.visible(raw, cols, masked);
        let max_sel_w = field_w.saturating_sub(18);
        if active && s.focused && editor.selected {
            let sel_w = measure_text(&visible, BODY_PX, false).min(max_sel_w);
            p.rect(208, y + 7, sel_w, 20, pal.selection);
        }
        p.text_sized(208, y + 8, &visible, BODY_PX, false, pal.ink);
        if active && s.focused && s.caret_visible && !s.saving && !editor.selected {
            let prefix: String = visible.chars().take(caret as usize).collect();
            let caret_x = 208 + measure_text_f32(&prefix, BODY_PX, false).round() as u32;
            p.rect(caret_x.min(198 + field_w - 8), y + 7, 1, 20, pal.focus);
        }
        if n == 3 {
            p.button_styled(
                [526, y, 66, 34],
                if s.show_password { "Hide" } else { "Show" },
                ButtonKind::Secondary,
                ControlState {
                    hovered: s.hovered == Some(Hit::ShowPassword),
                    pressed: s.pressed == Some(Hit::ShowPassword),
                    focused: s.active == SHOW_PASSWORD,
                    disabled: false,
                },
            );
        }
    }
    let toggle_help = [
        "Encrypt the broker connection.",
        "Lock the computer remotely.",
        "Put the computer to sleep.",
        "Turn off the connected display.",
        "Graceful restart (shown in HA Configuration).",
        "Graceful shutdown (shown in HA Configuration).",
        "Wake while the computer is offline.",
        "Put wake and shutdown on one switch.",
    ];
    for n in s.page.toggles() {
        let y = toggle_top(n);
        let disabled = n == TOGGLES.len() - 1 && !s.can_combine;
        p.text_bold(24, y + 1, TOGGLES[n], BODY_PX, pal.ink);
        p.text_sized(24, y + 21, toggle_help[n], SMALL_PX, false, pal.muted);
        let note = if disabled {
            Some("Needs wake & shutdown")
        } else if n == 0 && !s.enabled[0] {
            Some("Plain TCP")
        } else {
            None
        };
        if let Some(note) = note {
            let note_w = measure_text(note, SMALL_PX, false);
            p.text_sized(
                592 - TOGGLE_W - 10 - note_w,
                y + 9,
                note,
                SMALL_PX,
                false,
                pal.muted,
            );
        }
        p.toggle_switch(
            [592 - TOGGLE_W, y, TOGGLE_W, 34],
            s.enabled[n],
            ControlState {
                hovered: s.hovered == Some(Hit::Toggle(n)),
                pressed: s.pressed == Some(Hit::Toggle(n)),
                focused: s.active == LABELS.len() + n,
                disabled,
            },
        );
    }
    for (n, &(entity, label)) in s.page.entities().iter().enumerate() {
        let y = ENTITY_TOP + n as u32 * ENTITY_HEIGHT;
        let enabled = s.saved.exposes(entity);
        p.text_sized(24, y + 8, label, BODY_PX, false, pal.ink);
        if entity.ha_category() == Some(EntityCategory::Diagnostic) {
            let badge_x = 24 + measure_text(label, BODY_PX, false) + 10;
            if badge_x + 92 < 592 - TOGGLE_W - 12 {
                p.pill_tone(badge_x, y + 5, "Diagnostic", BadgeTone::Muted);
            }
        }
        p.toggle_switch(
            [592 - TOGGLE_W, y, TOGGLE_W, 34],
            enabled,
            ControlState {
                hovered: s.hovered == Some(Hit::Entity(n)),
                pressed: s.pressed == Some(Hit::Entity(n)),
                focused: s.active == ENTITY_START + n,
                disabled: false,
            },
        );
    }
    match s.page {
        Page::Broker => {
            p.text_sized(
                24,
                322,
                "Leave blank for local use or Wake on LAN only.",
                SMALL_PX,
                false,
                pal.muted,
            );
        }
        Page::Power => {
            p.text_sized(
                24,
                POWER_WAKE_MAC_TOP + 42,
                "Separate multiple MACs with commas (e.g. Ethernet + Wi-Fi).",
                SMALL_PX,
                false,
                pal.muted,
            );
            p.text_sized(
                24,
                POWER_WAKE_MAC_TOP + 59,
                "Set up HA for Wake and MQTT for remote power controls.",
                SMALL_PX,
                false,
                pal.muted,
            );
        }
        Page::Entities(Group::SystemHealth) => {
            p.text_sized(
                24,
                s.page.field_top(INTERVAL) + 41,
                "Range 5 to 3600 seconds. Readings depend on your hardware.",
                SMALL_PX,
                false,
                pal.muted,
            );
        }
        Page::Entities(_) => {}
    }
    let action_top = s.page.action_top();
    let mut lines = vec![String::new()];
    for word in s.message.split_whitespace() {
        let line = lines.last_mut().expect("message line");
        if line.chars().count() + word.chars().count() >= 76 {
            if lines.len() == 3 {
                break;
            }
            lines.push(word.chars().take(76).collect());
        } else {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    for (n, line) in lines.iter().enumerate() {
        p.text_sized(
            24,
            action_top - 46 + n as u32 * 17,
            line,
            SMALL_PX,
            false,
            if s.saving { pal.success } else { pal.error },
        );
    }
    p.footer_divider(24, W - 24, action_top - 12);
    p.button_styled(
        [336, action_top, 104, 36],
        "Cancel",
        ButtonKind::Secondary,
        ControlState {
            hovered: s.hovered == Some(Hit::Cancel),
            pressed: s.pressed == Some(Hit::Cancel),
            focused: s.active == CANCEL,
            disabled: false,
        },
    );
    let save = if s.saving {
        "Checking..."
    } else {
        "Save changes"
    };
    p.button_styled(
        [450, action_top, 142, 36],
        save,
        ButtonKind::Primary,
        ControlState {
            hovered: s.hovered == Some(Hit::Save),
            pressed: s.pressed == Some(Hit::Save),
            focused: s.active == SAVE,
            disabled: s.saving,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::super::dialog_canvas::Palette;
    use super::*;

    #[test]
    fn renders_mqtt_pages_at_hidpi() {
        let cfg = Config {
            host: "192.168.1.10".into(),
            port: 1883,
            username: "hexa".into(),
            password: "secret-password".into(),
            wake_mac: Some("AA:BB:CC:DD:EE:FF".into()),
            ..Config::default()
        };
        let fields = [
            cfg.host.clone(),
            cfg.port.to_string(),
            cfg.username.clone(),
            cfg.password.clone(),
            cfg.wake_mac.clone().unwrap_or_default(),
            cfg.metric_interval_secs.to_string(),
        ];
        let snap_dir = std::env::var_os("HEXA_SNAPSHOT_DIR").map(PathBuf::from);
        let cases = [
            (
                "mqtt_broker",
                Page::Broker,
                Palette::LIGHT,
                [false, false, false, false, false, false, false, false],
                false,
                0,
            ),
            (
                "mqtt_power",
                Page::Power,
                Palette::LIGHT,
                [false, true, true, false, false, false, true, false],
                false,
                TLS + 1,
            ),
            (
                "mqtt_entities_dark",
                Page::Entities(Group::SystemHealth),
                Palette::DARK,
                [false; 8],
                false,
                ENTITY_START,
            ),
        ];
        for (name, page, pal, enabled, can_combine, active) in cases {
            let h = page.height();
            let mut canvas = Canvas::new(W, h, pal.background);
            canvas.set_palette(pal);
            let mut editor = TextEdit::at_end(&fields[0]);
            paint_mqtt(
                &mut canvas,
                &MqttPaintState {
                    page,
                    fields: &fields,
                    enabled,
                    can_combine,
                    saved: &cfg,
                    active,
                    focused: true,
                    caret_visible: true,
                    saving: false,
                    show_password: false,
                    hovered: None,
                    pressed: None,
                    message: "",
                },
                &mut editor,
                W * 2,
                h * 2,
            );
            super::super::dialog_canvas::write_snapshot_png(
                &canvas,
                (W * 2, h * 2),
                snap_dir.as_deref(),
                name,
            );
        }
    }
}
