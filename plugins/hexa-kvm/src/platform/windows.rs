//! Windows Win32 input capture (`WH_MOUSE_LL` / `WH_KEYBOARD_LL`) and `SendInput` emulation.
use super::{CaptureCmd, CaptureEvent, ENTRY_COOLDOWN_MS, PermissionStatus, ScreenBounds};
use crate::{
    config::ScreenEdge,
    keymap::{
        EVDEV_ESC, EVDEV_LALT, EVDEV_LCTRL, EVDEV_LMETA, EVDEV_LSHIFT, EVDEV_RALT, EVDEV_RCTRL,
        EVDEV_RMETA, EVDEV_RSHIFT, HotkeyChord, evdev_to_windows_scancode,
        windows_scancode_to_evdev,
    },
    wire::{InputEvent, MouseButton},
};
use anyhow::{Result, bail};
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{LPARAM, LRESULT, POINT, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::{
        Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
            KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_HWHEEL,
            MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
            MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
            MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
        },
        WindowsAndMessaging::{
            CallNextHookEx, GetCursorPos, GetMessageW, GetSystemMetrics, KBDLLHOOKSTRUCT,
            LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT,
            PostThreadMessageW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN, SetCursorPos, SetWindowsHookExW, UnhookWindowsHookEx,
            WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
            WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT,
            WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
        },
    },
};

const WHEEL_DELTA: i32 = 120;
const XBUTTON1: u32 = 1;
const XBUTTON2: u32 = 2;

pub fn check_permissions() -> PermissionStatus {
    PermissionStatus {
        ok: true,
        message: String::new(),
        settings_url: None,
    }
}

fn display_bounds() -> ScreenBounds {
    // SAFETY: GetSystemMetrics takes constant metric indices with no preconditions.
    unsafe {
        let min_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let min_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        ScreenBounds {
            min_x,
            min_y,
            max_x: min_x + w,
            max_y: min_y + h,
        }
    }
}

struct HookState {
    enabled_edges: [bool; 4],
    pause_hotkey: Option<HotkeyChord>,
    remote_active: bool,
    park_x: i32,
    park_y: i32,
    last_x: i32,
    last_y: i32,
    last_exit: Instant,
    ctrl_down: bool,
    alt_down: bool,
    shift_down: bool,
    meta_down: bool,
    tx: Option<mpsc::Sender<CaptureEvent>>,
}

impl Default for HookState {
    fn default() -> Self {
        Self {
            enabled_edges: [false; 4],
            pause_hotkey: None,
            remote_active: false,
            park_x: 0,
            park_y: 0,
            last_x: 0,
            last_y: 0,
            last_exit: Instant::now() - Duration::from_secs(5),
            ctrl_down: false,
            alt_down: false,
            shift_down: false,
            meta_down: false,
            tx: None,
        }
    }
}

// ponytail: Win32 low-level hooks take no user-data pointer, so one global mutex holds active hook state.
fn hook_state() -> &'static Mutex<HookState> {
    static STATE: OnceLock<Mutex<HookState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(HookState::default()))
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: Standard Win32 hook chaining.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    // SAFETY: `lparam` points to `MSLLHOOKSTRUCT` when `code >= 0` in `WH_MOUSE_LL`.
    let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    if (info.flags & LLMHF_INJECTED) != 0 {
        // SAFETY: Standard Win32 hook chaining.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let mut st = hook_state().lock().unwrap();
    let msg = wparam.0 as u32;

    if !st.remote_active {
        if msg == WM_MOUSEMOVE {
            let x = info.pt.x;
            let y = info.pt.y;
            let dx = x - st.last_x;
            let dy = y - st.last_y;
            st.last_x = x;
            st.last_y = y;
            if st.last_exit.elapsed() >= Duration::from_millis(ENTRY_COOLDOWN_MS) {
                let bounds = display_bounds();
                if let Some((edge, pos_norm)) =
                    bounds.detect_edge_cross(x, y, dx, dy, st.enabled_edges)
                {
                    let (cx, cy) = bounds.center();
                    st.remote_active = true;
                    st.park_x = cx;
                    st.park_y = cy;
                    if let Some(tx) = st.tx.as_ref() {
                        let _ = tx.send(CaptureEvent::EdgeCrossed { edge, pos_norm });
                    }
                    drop(st);
                    // SAFETY: Moves cursor to screen center so subsequent deltas are unclamped.
                    let _ = unsafe { SetCursorPos(cx, cy) };
                    return LRESULT(1);
                }
            }
        }
        drop(st);
        // SAFETY: Standard Win32 hook chaining.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let mut re_park = None;
    if let Some(tx) = st.tx.as_ref() {
        match msg {
            WM_MOUSEMOVE => {
                let dx = info.pt.x - st.park_x;
                let dy = info.pt.y - st.park_y;
                if dx != 0 || dy != 0 {
                    let _ = tx.send(CaptureEvent::Input(InputEvent::MouseMove { dx, dy }));
                    re_park = Some((st.park_x, st.park_y));
                }
            }
            WM_LBUTTONDOWN => {
                let _ = tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: true,
                }));
            }
            WM_LBUTTONUP => {
                let _ = tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: false,
                }));
            }
            WM_RBUTTONDOWN => {
                let _ = tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                    button: MouseButton::Right,
                    pressed: true,
                }));
            }
            WM_RBUTTONUP => {
                let _ = tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                    button: MouseButton::Right,
                    pressed: false,
                }));
            }
            WM_MBUTTONDOWN => {
                let _ = tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                    button: MouseButton::Middle,
                    pressed: true,
                }));
            }
            WM_MBUTTONUP => {
                let _ = tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                    button: MouseButton::Middle,
                    pressed: false,
                }));
            }
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let hi = (info.mouseData >> 16) & 0xFFFF;
                let button = match hi {
                    XBUTTON1 => Some(MouseButton::Back),
                    XBUTTON2 => Some(MouseButton::Forward),
                    _ => None,
                };
                if let Some(button) = button {
                    let _ = tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                        button,
                        pressed: msg == WM_XBUTTONDOWN,
                    }));
                }
            }
            WM_MOUSEWHEEL => {
                let delta = ((info.mouseData >> 16) as i16) / (WHEEL_DELTA as i16);
                let dy = if delta == 0 {
                    ((info.mouseData >> 16) as i16).signum()
                } else {
                    delta
                };
                let _ = tx.send(CaptureEvent::Input(InputEvent::MouseScroll { dx: 0, dy }));
            }
            WM_MOUSEHWHEEL => {
                let delta = ((info.mouseData >> 16) as i16) / (WHEEL_DELTA as i16);
                let dx = if delta == 0 {
                    ((info.mouseData >> 16) as i16).signum()
                } else {
                    delta
                };
                let _ = tx.send(CaptureEvent::Input(InputEvent::MouseScroll { dx, dy: 0 }));
            }
            _ => {}
        }
    }
    drop(st);
    if let Some((px, py)) = re_park {
        // SAFETY: Re-centers parked cursor while swallowing local movement.
        let _ = unsafe { SetCursorPos(px, py) };
    }
    LRESULT(1)
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: Standard Win32 hook chaining.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    // SAFETY: `lparam` points to `KBDLLHOOKSTRUCT` when `code >= 0` in `WH_KEYBOARD_LL`.
    let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    if (info.flags.0 & LLKHF_INJECTED.0) != 0 {
        // SAFETY: Standard Win32 hook chaining.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let mut st = hook_state().lock().unwrap();
    if !st.remote_active {
        drop(st);
        // SAFETY: Standard Win32 hook chaining.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let msg = wparam.0 as u32;
    let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
    let released = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
    if !pressed && !released {
        drop(st);
        // SAFETY: Standard Win32 hook chaining.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let extended = (info.flags.0 & LLKHF_EXTENDED.0) != 0;
    if let Some(evdev) = windows_scancode_to_evdev(info.scanCode as u16, extended) {
        match evdev {
            EVDEV_LCTRL | EVDEV_RCTRL => st.ctrl_down = pressed,
            EVDEV_LALT | EVDEV_RALT => st.alt_down = pressed,
            EVDEV_LSHIFT | EVDEV_RSHIFT => st.shift_down = pressed,
            EVDEV_LMETA | EVDEV_RMETA => st.meta_down = pressed,
            _ => {}
        }
        let custom_hit = st.pause_hotkey.is_some_and(|hk| {
            hk.matches(
                evdev,
                st.ctrl_down,
                st.alt_down,
                st.shift_down,
                st.meta_down,
            )
        });
        let failsafe_hit = evdev == EVDEV_ESC && st.ctrl_down && st.alt_down;
        if pressed && (custom_hit || failsafe_hit) {
            st.remote_active = false;
            st.ctrl_down = false;
            st.alt_down = false;
            st.shift_down = false;
            st.meta_down = false;
            st.last_exit = Instant::now();
            if let Some(tx) = st.tx.as_ref() {
                let _ = tx.send(CaptureEvent::EmergencyRelease);
            }
            return LRESULT(1);
        }
        if let Some(tx) = st.tx.as_ref() {
            let _ = tx.send(CaptureEvent::Input(InputEvent::Key { evdev, pressed }));
        }
    }
    LRESULT(1)
}

pub struct HostCaptureImpl {
    thread_id: Arc<AtomicU32>,
    running: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl HostCaptureImpl {
    pub fn start(
        enabled_edges: [bool; 4],
        pause_hotkey: Option<HotkeyChord>,
        tx: mpsc::Sender<CaptureEvent>,
    ) -> Result<Self> {
        {
            let mut st = hook_state().lock().unwrap();
            st.enabled_edges = enabled_edges;
            st.pause_hotkey = pause_hotkey;
            st.remote_active = false;
            st.ctrl_down = false;
            st.alt_down = false;
            st.shift_down = false;
            st.meta_down = false;
            st.last_exit = Instant::now() - Duration::from_secs(5);
            st.tx = Some(tx);
        }
        let thread_id = Arc::new(AtomicU32::new(0));
        let running = Arc::new(AtomicBool::new(true));
        let (init_tx, init_rx) = mpsc::channel::<Result<()>>();
        let tid_bg = Arc::clone(&thread_id);
        let run_bg = Arc::clone(&running);

        let handle = thread::Builder::new()
            .name("kvm-win-hooks".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                // SAFETY: Installs thread-local Win32 low-level hooks and pumps message loop until WM_QUIT.
                unsafe {
                    tid_bg.store(GetCurrentThreadId(), Ordering::SeqCst);
                    let m_hook =
                        match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0) {
                            Ok(h) => h,
                            Err(e) => {
                                let _ = init_tx.send(Err(anyhow::anyhow!(
                                    "SetWindowsHookExW(WH_MOUSE_LL) failed: {e}"
                                )));
                                return;
                            }
                        };
                    let k_hook = match SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(keyboard_hook_proc),
                        None,
                        0,
                    ) {
                        Ok(h) => h,
                        Err(e) => {
                            let _ = UnhookWindowsHookEx(m_hook);
                            let _ = init_tx.send(Err(anyhow::anyhow!(
                                "SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}"
                            )));
                            return;
                        }
                    };
                    let _ = init_tx.send(Ok(()));
                    let mut msg = MSG::default();
                    while run_bg.load(Ordering::SeqCst)
                        && GetMessageW(&mut msg, None, 0, 0).as_bool()
                    {}
                    let _ = UnhookWindowsHookEx(k_hook);
                    let _ = UnhookWindowsHookEx(m_hook);
                }
            })?;

        match init_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                thread_id,
                running,
                handle: Some(handle),
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => bail!("Timed out initializing Windows input hooks"),
        }
    }

    pub fn send(&self, cmd: CaptureCmd) {
        match cmd {
            CaptureCmd::SetEnabledEdges(edges) => {
                hook_state().lock().unwrap().enabled_edges = edges;
            }
            CaptureCmd::SetPauseHotkey(hk) => {
                hook_state().lock().unwrap().pause_hotkey = hk;
            }
            CaptureCmd::EnterRemote => {
                let (cx, cy) = display_bounds().center();
                let mut st = hook_state().lock().unwrap();
                st.remote_active = true;
                st.park_x = cx;
                st.park_y = cy;
                drop(st);
                // SAFETY: Parks cursor at screen center while controlling remote PC.
                let _ = unsafe { SetCursorPos(cx, cy) };
            }
            CaptureCmd::ExitRemote { edge, pos_norm } => {
                let warp = edge.map(|e| display_bounds().entry_point(e, pos_norm));
                let mut st = hook_state().lock().unwrap();
                st.remote_active = false;
                st.ctrl_down = false;
                st.alt_down = false;
                st.shift_down = false;
                st.meta_down = false;
                st.last_exit = Instant::now();
                if let Some((x, y)) = warp {
                    st.last_x = x;
                    st.last_y = y;
                }
                drop(st);
                if let Some((x, y)) = warp {
                    // SAFETY: Places cursor on re-entry edge.
                    let _ = unsafe { SetCursorPos(x, y) };
                }
            }
            CaptureCmd::Stop => {
                self.running.store(false, Ordering::SeqCst);
                {
                    let mut st = hook_state().lock().unwrap();
                    st.remote_active = false;
                    st.tx = None;
                }
                let tid = self.thread_id.load(Ordering::SeqCst);
                if tid != 0 {
                    // SAFETY: Posts WM_QUIT to terminate the hook thread's GetMessageW loop.
                    let _ = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
                }
            }
        }
    }
}

impl Drop for HostCaptureImpl {
    fn drop(&mut self) {
        self.send(CaptureCmd::Stop);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub struct ClientEmulatorImpl {
    held_buttons: HashSet<u8>,
    held_keys: HashSet<u16>,
}

impl ClientEmulatorImpl {
    pub fn new() -> Result<Self> {
        Ok(Self {
            held_buttons: HashSet::new(),
            held_keys: HashSet::new(),
        })
    }

    pub fn enter(&mut self, entry_edge: ScreenEdge, pos_norm: u16) {
        let (x, y) = display_bounds().entry_point(entry_edge, pos_norm);
        // SAFETY: Places cursor at entry edge point.
        let _ = unsafe { SetCursorPos(x, y) };
    }

    pub fn apply(&mut self, event: InputEvent, return_edge: Option<ScreenEdge>) -> Option<u16> {
        match event {
            InputEvent::MouseMove { dx, dy } => {
                let mut pt = POINT::default();
                // SAFETY: Valid POINT pointer.
                let has_pos = unsafe { GetCursorPos(&mut pt).is_ok() };
                if has_pos
                    && let Some(edge) = return_edge
                    && let Some(norm) =
                        display_bounds().detect_return_cross(pt.x, pt.y, dx, dy, edge)
                {
                    return Some(norm);
                }
                send_mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE);
            }
            InputEvent::MouseButton { button, pressed } => {
                if pressed {
                    self.held_buttons.insert(button as u8);
                } else {
                    self.held_buttons.remove(&(button as u8));
                }
                let (flags, data) = match (button, pressed) {
                    (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                    (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                    (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                    (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
                    (MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1),
                    (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
                    (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2),
                };
                send_mouse_input(0, 0, data, flags);
            }
            InputEvent::MouseScroll { dx, dy } => {
                if dy != 0 {
                    send_mouse_input(
                        0,
                        0,
                        (i32::from(dy) * WHEEL_DELTA) as u32,
                        MOUSEEVENTF_WHEEL,
                    );
                }
                if dx != 0 {
                    send_mouse_input(
                        0,
                        0,
                        (i32::from(dx) * WHEEL_DELTA) as u32,
                        MOUSEEVENTF_HWHEEL,
                    );
                }
            }
            InputEvent::Key { evdev, pressed } => {
                if pressed {
                    self.held_keys.insert(evdev);
                } else {
                    self.held_keys.remove(&evdev);
                }
                if let Some((sc, ext)) = evdev_to_windows_scancode(evdev) {
                    send_key_scancode(sc, ext, pressed);
                }
            }
        }
        None
    }

    pub fn release_all(&mut self) {
        for evdev in self.held_keys.drain() {
            if let Some((sc, ext)) = evdev_to_windows_scancode(evdev) {
                send_key_scancode(sc, ext, false);
            }
        }
        for b in self.held_buttons.drain() {
            if let Some(btn) = MouseButton::from_u8(b) {
                let (flags, data) = match btn {
                    MouseButton::Left => (MOUSEEVENTF_LEFTUP, 0),
                    MouseButton::Right => (MOUSEEVENTF_RIGHTUP, 0),
                    MouseButton::Middle => (MOUSEEVENTF_MIDDLEUP, 0),
                    MouseButton::Back => (MOUSEEVENTF_XUP, XBUTTON1),
                    MouseButton::Forward => (MOUSEEVENTF_XUP, XBUTTON2),
                };
                send_mouse_input(0, 0, data, flags);
            }
        }
    }
}

fn send_mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    // SAFETY: `input` is a valid initialized Win32 `INPUT` struct.
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

fn send_key_scancode(scancode: u16, extended: bool, pressed: bool) {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: Default::default(),
                wScan: scancode,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    // SAFETY: `input` is a valid initialized Win32 `INPUT` struct.
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}
