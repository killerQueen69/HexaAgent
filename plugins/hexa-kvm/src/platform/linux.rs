//! Linux X11 input capture (root grab + warp) and `XTest` emulation.
// ponytail: uses X11/XTest via `x11rb` (already a repo dep); upgrade to Wayland `libei`/`ashpd`
// if native non-XWayland capture/injection is needed.
use super::{CaptureCmd, CaptureEvent, ENTRY_COOLDOWN_MS, PermissionStatus, ScreenBounds};
use crate::{
    config::ScreenEdge,
    keymap::{
        EVDEV_ESC, EVDEV_LALT, EVDEV_LCTRL, EVDEV_LMETA, EVDEV_LSHIFT, EVDEV_RALT, EVDEV_RCTRL,
        EVDEV_RMETA, EVDEV_RSHIFT, HotkeyChord, evdev_to_x11, x11_to_evdev,
    },
    wire::{InputEvent, MouseButton},
};
use anyhow::{Context, Result};
use std::{
    collections::HashSet,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    CURRENT_TIME,
    connection::Connection,
    protocol::{
        Event,
        xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt as _, EventMask, GrabMode,
            KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
        },
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

pub fn check_permissions() -> PermissionStatus {
    if std::env::var_os("DISPLAY").is_none() {
        let detail = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            "Pure Wayland session without X11/XWayland DISPLAY is not yet supported."
        } else {
            "No X11 DISPLAY environment variable detected."
        };
        return PermissionStatus {
            ok: false,
            message: detail.into(),
            settings_url: None,
        };
    }
    PermissionStatus {
        ok: true,
        message: String::new(),
        settings_url: None,
    }
}

fn screen_bounds(conn: &RustConnection, screen_num: usize) -> ScreenBounds {
    let screen = &conn.setup().roots[screen_num];
    ScreenBounds {
        min_x: 0,
        min_y: 0,
        max_x: i32::from(screen.width_in_pixels),
        max_y: i32::from(screen.height_in_pixels),
    }
}

pub struct HostCaptureImpl {
    cmd_tx: mpsc::Sender<CaptureCmd>,
}

impl HostCaptureImpl {
    pub fn start(
        enabled_edges: [bool; 4],
        pause_hotkey: Option<HotkeyChord>,
        tx: mpsc::Sender<CaptureEvent>,
    ) -> Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<CaptureCmd>();
        let (init_tx, init_rx) = mpsc::channel::<Result<()>>();
        thread::Builder::new()
            .name("kvm-x11-capture".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let (conn, screen_num) = match RustConnection::connect(None) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = init_tx.send(Err(anyhow::anyhow!("X11 connect failed: {e}")));
                        return;
                    }
                };
                let root = conn.setup().roots[screen_num].root;
                let _ = init_tx.send(Ok(()));

                let mut edges = enabled_edges;
                let mut pause_hk = pause_hotkey;
                let mut remote = false;
                let mut last_x = 0i32;
                let mut last_y = 0i32;
                let mut park_x = 0i32;
                let mut park_y = 0i32;
                let mut last_exit = Instant::now() - Duration::from_secs(5);
                let mut ctrl_down = false;
                let mut alt_down = false;
                let mut shift_down = false;
                let mut meta_down = false;

                loop {
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            CaptureCmd::SetEnabledEdges(e) => edges = e,
                            CaptureCmd::SetPauseHotkey(hk) => pause_hk = hk,
                            CaptureCmd::EnterRemote => {
                                if !remote {
                                    let b = screen_bounds(&conn, screen_num);
                                    let (cx, cy) = b.center();
                                    if grab_all(&conn, root).is_ok() {
                                        remote = true;
                                        park_x = cx;
                                        park_y = cy;
                                        let _ = conn.warp_pointer(
                                            x11rb::NONE,
                                            root,
                                            0,
                                            0,
                                            0,
                                            0,
                                            cx as i16,
                                            cy as i16,
                                        );
                                        let _ = conn.flush();
                                    }
                                }
                            }
                            CaptureCmd::ExitRemote { edge, pos_norm } => {
                                if remote {
                                    ungrab_all(&conn);
                                    remote = false;
                                    ctrl_down = false;
                                    alt_down = false;
                                    last_exit = Instant::now();
                                    if let Some(edge) = edge {
                                        let (x, y) = screen_bounds(&conn, screen_num)
                                            .entry_point(edge, pos_norm);
                                        last_x = x;
                                        last_y = y;
                                        let _ = conn.warp_pointer(
                                            x11rb::NONE,
                                            root,
                                            0,
                                            0,
                                            0,
                                            0,
                                            x as i16,
                                            y as i16,
                                        );
                                        let _ = conn.flush();
                                    }
                                }
                            }
                            CaptureCmd::Stop => {
                                if remote {
                                    ungrab_all(&conn);
                                }
                                return;
                            }
                        }
                    }

                    if !remote {
                        if let Some(reply) =
                            conn.query_pointer(root).ok().and_then(|c| c.reply().ok())
                        {
                            let x = i32::from(reply.root_x);
                            let y = i32::from(reply.root_y);
                            let dx = x - last_x;
                            let dy = y - last_y;
                            last_x = x;
                            last_y = y;
                            if last_exit.elapsed() >= Duration::from_millis(ENTRY_COOLDOWN_MS) {
                                let b = screen_bounds(&conn, screen_num);
                                if let Some((edge, pos_norm)) =
                                    b.detect_edge_cross(x, y, dx, dy, edges)
                                {
                                    let (cx, cy) = b.center();
                                    if grab_all(&conn, root).is_ok() {
                                        remote = true;
                                        park_x = cx;
                                        park_y = cy;
                                        let _ = conn.warp_pointer(
                                            x11rb::NONE,
                                            root,
                                            0,
                                            0,
                                            0,
                                            0,
                                            cx as i16,
                                            cy as i16,
                                        );
                                        let _ = conn.flush();
                                        let _ =
                                            tx.send(CaptureEvent::EdgeCrossed { edge, pos_norm });
                                    }
                                }
                            }
                        }
                        thread::sleep(Duration::from_millis(12));
                        continue;
                    }

                    while let Ok(Some(ev)) = conn.poll_for_event() {
                        match ev {
                            Event::MotionNotify(m) => {
                                let dx = i32::from(m.root_x) - park_x;
                                let dy = i32::from(m.root_y) - park_y;
                                if dx != 0 || dy != 0 {
                                    let _ = tx.send(CaptureEvent::Input(InputEvent::MouseMove {
                                        dx,
                                        dy,
                                    }));
                                    let _ = conn.warp_pointer(
                                        x11rb::NONE,
                                        root,
                                        0,
                                        0,
                                        0,
                                        0,
                                        park_x as i16,
                                        park_y as i16,
                                    );
                                    let _ = conn.flush();
                                }
                            }
                            Event::ButtonPress(b) => match b.detail {
                                4 => {
                                    let _ = tx.send(CaptureEvent::Input(InputEvent::MouseScroll {
                                        dx: 0,
                                        dy: 1,
                                    }));
                                }
                                5 => {
                                    let _ = tx.send(CaptureEvent::Input(InputEvent::MouseScroll {
                                        dx: 0,
                                        dy: -1,
                                    }));
                                }
                                6 => {
                                    let _ = tx.send(CaptureEvent::Input(InputEvent::MouseScroll {
                                        dx: -1,
                                        dy: 0,
                                    }));
                                }
                                7 => {
                                    let _ = tx.send(CaptureEvent::Input(InputEvent::MouseScroll {
                                        dx: 1,
                                        dy: 0,
                                    }));
                                }
                                other => {
                                    if let Some(btn) = x11_button(other) {
                                        let _ =
                                            tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                                                button: btn,
                                                pressed: true,
                                            }));
                                    }
                                }
                            },
                            Event::ButtonRelease(b) => {
                                if let Some(btn) = x11_button(b.detail) {
                                    let _ = tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                                        button: btn,
                                        pressed: false,
                                    }));
                                }
                            }
                            Event::KeyPress(k) => {
                                if let Some(evdev) = x11_to_evdev(k.detail) {
                                    match evdev {
                                        EVDEV_LCTRL | EVDEV_RCTRL => ctrl_down = true,
                                        EVDEV_LALT | EVDEV_RALT => alt_down = true,
                                        EVDEV_LSHIFT | EVDEV_RSHIFT => shift_down = true,
                                        EVDEV_LMETA | EVDEV_RMETA => meta_down = true,
                                        _ => {}
                                    }
                                    let custom_hit = pause_hk.is_some_and(|hk| {
                                        hk.matches(
                                            evdev, ctrl_down, alt_down, shift_down, meta_down,
                                        )
                                    });
                                    let failsafe_hit = evdev == EVDEV_ESC && ctrl_down && alt_down;
                                    if custom_hit || failsafe_hit {
                                        ungrab_all(&conn);
                                        remote = false;
                                        ctrl_down = false;
                                        alt_down = false;
                                        shift_down = false;
                                        meta_down = false;
                                        last_exit = Instant::now();
                                        let _ = tx.send(CaptureEvent::EmergencyRelease);
                                        break;
                                    }
                                    let _ = tx.send(CaptureEvent::Input(InputEvent::Key {
                                        evdev,
                                        pressed: true,
                                    }));
                                }
                            }
                            Event::KeyRelease(k) => {
                                if let Some(evdev) = x11_to_evdev(k.detail) {
                                    match evdev {
                                        EVDEV_LCTRL | EVDEV_RCTRL => ctrl_down = false,
                                        EVDEV_LALT | EVDEV_RALT => alt_down = false,
                                        EVDEV_LSHIFT | EVDEV_RSHIFT => shift_down = false,
                                        EVDEV_LMETA | EVDEV_RMETA => meta_down = false,
                                        _ => {}
                                    }
                                    let _ = tx.send(CaptureEvent::Input(InputEvent::Key {
                                        evdev,
                                        pressed: false,
                                    }));
                                }
                            }
                            _ => {}
                        }
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            })?;

        match init_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self { cmd_tx }),
            Ok(Err(e)) => Err(e),
            Err(_) => anyhow::bail!("Timed out initializing X11 capture"),
        }
    }

    pub fn send(&self, cmd: CaptureCmd) {
        let _ = self.cmd_tx.send(cmd);
    }
}

impl Drop for HostCaptureImpl {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(CaptureCmd::Stop);
    }
}

fn grab_all(conn: &RustConnection, root: u32) -> Result<()> {
    let mask = EventMask::POINTER_MOTION | EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE;
    let _ = conn
        .grab_pointer(
            false,
            root,
            mask,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            CURRENT_TIME,
        )?
        .reply()?;
    let _ = conn
        .grab_keyboard(false, root, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?
        .reply()?;
    Ok(())
}

fn ungrab_all(conn: &RustConnection) {
    let _ = conn.ungrab_pointer(CURRENT_TIME);
    let _ = conn.ungrab_keyboard(CURRENT_TIME);
    let _ = conn.flush();
}

fn x11_button(detail: u8) -> Option<MouseButton> {
    match detail {
        1 => Some(MouseButton::Left),
        2 => Some(MouseButton::Middle),
        3 => Some(MouseButton::Right),
        8 => Some(MouseButton::Back),
        9 => Some(MouseButton::Forward),
        _ => None,
    }
}

fn button_to_x11(btn: MouseButton) -> u8 {
    match btn {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
        MouseButton::Back => 8,
        MouseButton::Forward => 9,
    }
}

pub struct ClientEmulatorImpl {
    conn: RustConnection,
    screen_num: usize,
    root: u32,
    held_buttons: HashSet<u8>,
    held_keys: HashSet<u16>,
}

impl ClientEmulatorImpl {
    pub fn new() -> Result<Self> {
        let (conn, screen_num) = RustConnection::connect(None).context("X11 connect failed")?;
        let root = conn.setup().roots[screen_num].root;
        Ok(Self {
            conn,
            screen_num,
            root,
            held_buttons: HashSet::new(),
            held_keys: HashSet::new(),
        })
    }

    pub fn enter(&mut self, entry_edge: ScreenEdge, pos_norm: u16) {
        let (x, y) = screen_bounds(&self.conn, self.screen_num).entry_point(entry_edge, pos_norm);
        let _ = self
            .conn
            .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, x as i16, y as i16);
        let _ = self.conn.flush();
    }

    pub fn apply(&mut self, event: InputEvent, return_edge: Option<ScreenEdge>) -> Option<u16> {
        match event {
            InputEvent::MouseMove { dx, dy } => {
                if let Some(edge) = return_edge
                    && let Some(reply) = self
                        .conn
                        .query_pointer(self.root)
                        .ok()
                        .and_then(|c| c.reply().ok())
                    && let Some(norm) = screen_bounds(&self.conn, self.screen_num)
                        .detect_return_cross(
                            i32::from(reply.root_x),
                            i32::from(reply.root_y),
                            dx,
                            dy,
                            edge,
                        )
                {
                    return Some(norm);
                }
                let _ = self.conn.xtest_fake_input(
                    MOTION_NOTIFY_EVENT,
                    1, // relative
                    CURRENT_TIME,
                    self.root,
                    dx as i16,
                    dy as i16,
                    0,
                );
                let _ = self.conn.flush();
            }
            InputEvent::MouseButton { button, pressed } => {
                if pressed {
                    self.held_buttons.insert(button as u8);
                } else {
                    self.held_buttons.remove(&(button as u8));
                }
                let ev = if pressed {
                    BUTTON_PRESS_EVENT
                } else {
                    BUTTON_RELEASE_EVENT
                };
                let _ = self.conn.xtest_fake_input(
                    ev,
                    button_to_x11(button),
                    CURRENT_TIME,
                    self.root,
                    0,
                    0,
                    0,
                );
                let _ = self.conn.flush();
            }
            InputEvent::MouseScroll { dx, dy } => {
                let click = |btn: u8, count: i16| {
                    for _ in 0..count.abs().min(10) {
                        let _ = self.conn.xtest_fake_input(
                            BUTTON_PRESS_EVENT,
                            btn,
                            CURRENT_TIME,
                            self.root,
                            0,
                            0,
                            0,
                        );
                        let _ = self.conn.xtest_fake_input(
                            BUTTON_RELEASE_EVENT,
                            btn,
                            CURRENT_TIME,
                            self.root,
                            0,
                            0,
                            0,
                        );
                    }
                };
                if dy > 0 {
                    click(4, dy);
                } else if dy < 0 {
                    click(5, dy);
                }
                if dx < 0 {
                    click(6, dx);
                } else if dx > 0 {
                    click(7, dx);
                }
                let _ = self.conn.flush();
            }
            InputEvent::Key { evdev, pressed } => {
                if pressed {
                    self.held_keys.insert(evdev);
                } else {
                    self.held_keys.remove(&evdev);
                }
                if let Some(kc) = evdev_to_x11(evdev) {
                    let ev = if pressed {
                        KEY_PRESS_EVENT
                    } else {
                        KEY_RELEASE_EVENT
                    };
                    let _ = self
                        .conn
                        .xtest_fake_input(ev, kc, CURRENT_TIME, self.root, 0, 0, 0);
                    let _ = self.conn.flush();
                }
            }
        }
        None
    }

    pub fn release_all(&mut self) {
        for evdev in self.held_keys.drain() {
            if let Some(kc) = evdev_to_x11(evdev) {
                let _ = self.conn.xtest_fake_input(
                    KEY_RELEASE_EVENT,
                    kc,
                    CURRENT_TIME,
                    self.root,
                    0,
                    0,
                    0,
                );
            }
        }
        for b in self.held_buttons.drain() {
            if let Some(btn) = MouseButton::from_u8(b) {
                let _ = self.conn.xtest_fake_input(
                    BUTTON_RELEASE_EVENT,
                    button_to_x11(btn),
                    CURRENT_TIME,
                    self.root,
                    0,
                    0,
                    0,
                );
            }
        }
        let _ = self.conn.flush();
    }
}
