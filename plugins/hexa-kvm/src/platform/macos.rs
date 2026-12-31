//! macOS CoreGraphics input capture (`CGEventTap`) and emulation (`CGEventPost`).
use super::{CaptureCmd, CaptureEvent, ENTRY_COOLDOWN_MS, PermissionStatus, ScreenBounds};
use crate::{
    config::ScreenEdge,
    keymap::{
        EVDEV_CAPSLOCK, EVDEV_ESC, EVDEV_LALT, EVDEV_LCTRL, EVDEV_LMETA, EVDEV_LSHIFT, EVDEV_RALT,
        EVDEV_RCTRL, EVDEV_RMETA, EVDEV_RSHIFT, HotkeyChord, evdev_to_macos, macos_to_evdev,
    },
    wire::{InputEvent, MouseButton},
};
use anyhow::{Result, bail};
use std::{
    collections::HashSet,
    ffi::c_void,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

type CGEventRef = *mut c_void;
type CGEventTapProxy = *mut c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFStringRef = *const c_void;
type CGDirectDisplayID = u32;

type CGEventTapCallBack = extern "C" fn(
    proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

// CGEventType constants
const KCG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const KCG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const KCG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const KCG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const KCG_EVENT_MOUSE_MOVED: u32 = 5;
const KCG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const KCG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const KCG_EVENT_KEY_DOWN: u32 = 10;
const KCG_EVENT_KEY_UP: u32 = 11;
const KCG_EVENT_FLAGS_CHANGED: u32 = 12;
const KCG_EVENT_SCROLL_WHEEL: u32 = 22;
const KCG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const KCG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const KCG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
const KCG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFFFFFE;
const KCG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFFFFFF;

// CGEventField constants
const KCG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
const KCG_MOUSE_EVENT_DELTA_X: u32 = 4;
const KCG_MOUSE_EVENT_DELTA_Y: u32 = 5;
const KCG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
const KCG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1: u32 = 11;
const KCG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2: u32 = 12;
const KCG_EVENT_SOURCE_USER_DATA: u32 = 42;

// CGEventFlags bits
const FLAG_ALPHA_SHIFT: u64 = 1 << 16;
const FLAG_SHIFT: u64 = 1 << 17;
const FLAG_CONTROL: u64 = 1 << 18;
const FLAG_ALTERNATE: u64 = 1 << 19;
const FLAG_COMMAND: u64 = 1 << 20;

const KCG_HID_EVENT_TAP: u32 = 0;
const KCG_SESSION_EVENT_TAP: u32 = 1;
const KCG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const KCG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
const KCG_EVENT_NULL: u32 = 0;
const KCG_SCROLL_UNIT_LINE: u32 = 1;
const KCF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const HEXA_KVM_EVENT_MARKER: i64 = 0x484B_564D; // "HKVM"
const BOUNDS_CACHE_TTL: Duration = Duration::from_secs(2);

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut CGDirectDisplayID,
        display_count: *mut u32,
    ) -> i32;
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventSetType(event: CGEventRef, event_type: u32);
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventCreateMouseEvent(
        source: *mut c_void,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: *mut c_void,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent(
        source: *mut c_void,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
    ) -> CGEventRef;
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
    fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
    fn CGDisplayHideCursor(display: CGDirectDisplayID) -> i32;
    fn CGDisplayShowCursor(display: CGDirectDisplayID) -> i32;
    fn CGSMainConnectionID() -> i32;
    fn CGSSetConnectionProperty(
        cid: i32,
        target_cid: i32,
        key: CFStringRef,
        value: *const c_void,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    static kCFBooleanTrue: *const c_void;
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const std::ffi::c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: CFRunLoopRef);
    fn CFRelease(cf: *const c_void);
}

pub fn check_permissions() -> PermissionStatus {
    // SAFETY: AXIsProcessTrusted has no preconditions.
    let trusted = unsafe { AXIsProcessTrusted() != 0 };
    if trusted {
        PermissionStatus {
            ok: true,
            message: String::new(),
            settings_url: None,
        }
    } else {
        PermissionStatus {
            ok: false,
            message: "Grant Accessibility & Input Monitoring to HexaAgent in System Settings -> Privacy & Security.".into(),
            settings_url: Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"),
        }
    }
}

/// Unlock background cursor hiding/disassociation on macOS (same WindowServer property used by
/// Synergy / Deskflow / Barrier so `CGDisplayHideCursor` works from a headless sidecar process).
fn enable_background_cursor_control() {
    // SAFETY: Private CoreGraphics SPI with valid UTF-8 CFString key and kCFBooleanTrue value.
    unsafe {
        let key = CFStringCreateWithCString(
            std::ptr::null(),
            c"SetsCursorInBackground".as_ptr(),
            KCF_STRING_ENCODING_UTF8,
        );
        if !key.is_null() {
            let cid = CGSMainConnectionID();
            let _ = CGSSetConnectionProperty(cid, cid, key, kCFBooleanTrue);
            CFRelease(key);
        }
    }
}

fn active_display_ids() -> Vec<CGDirectDisplayID> {
    let mut displays = [0u32; 16];
    let mut count = 0u32;
    // SAFETY: Valid buffer and count pointer.
    let err =
        unsafe { CGGetActiveDisplayList(displays.len() as u32, displays.as_mut_ptr(), &mut count) };
    if err != 0 || count == 0 {
        // SAFETY: CGMainDisplayID has no preconditions.
        return vec![unsafe { CGMainDisplayID() }];
    }
    displays[..(count as usize).min(displays.len())].to_vec()
}

fn display_bounds() -> ScreenBounds {
    let ids = active_display_ids();
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for id in ids {
        // SAFETY: Display ID came from active_display_ids().
        let r = unsafe { CGDisplayBounds(id) };
        min_x = min_x.min(r.origin.x.floor() as i32);
        min_y = min_y.min(r.origin.y.floor() as i32);
        max_x = max_x.max((r.origin.x + r.size.width).ceil() as i32);
        max_y = max_y.max((r.origin.y + r.size.height).ceil() as i32);
    }
    ScreenBounds {
        min_x,
        min_y,
        max_x,
        max_y,
    }
}

struct TapShared {
    enabled_edges: Mutex<[bool; 4]>,
    pause_hotkey: Mutex<Option<HotkeyChord>>,
    remote_active: AtomicBool,
    last_exit: Mutex<Instant>,
    cached_bounds: Mutex<(ScreenBounds, Instant)>,
    park_pos: Mutex<(i32, i32)>,
    hidden_displays: Mutex<Vec<CGDirectDisplayID>>,
    tap_port: Mutex<usize>,
    run_loop: Mutex<usize>,
    tx: mpsc::Sender<CaptureEvent>,
    mod_flags: Mutex<u64>,
}

impl TapShared {
    fn bounds(&self) -> ScreenBounds {
        let mut guard = self.cached_bounds.lock().unwrap();
        if guard.1.elapsed() >= BOUNDS_CACHE_TTL {
            *guard = (display_bounds(), Instant::now());
        }
        guard.0
    }

    fn set_remote(&self, active: bool, warp_to: Option<(ScreenEdge, u16)>) {
        let was = self.remote_active.swap(active, Ordering::SeqCst);
        if active && !was {
            enable_background_cursor_control();
            let bounds = display_bounds();
            *self.cached_bounds.lock().unwrap() = (bounds, Instant::now());
            let (cx, cy) = bounds.center();
            *self.park_pos.lock().unwrap() = (cx, cy);
            let displays = active_display_ids();
            // SAFETY: Hide cursor on every active display, warp to center, then disassociate mouse.
            unsafe {
                for &d in &displays {
                    CGDisplayHideCursor(d);
                }
                CGWarpMouseCursorPosition(CGPoint {
                    x: f64::from(cx),
                    y: f64::from(cy),
                });
                CGAssociateMouseAndMouseCursorPosition(false);
            }
            *self.hidden_displays.lock().unwrap() = displays;
        } else if !active && was {
            *self.last_exit.lock().unwrap() = Instant::now();
            let displays = std::mem::take(&mut *self.hidden_displays.lock().unwrap());
            // SAFETY: Restores cursor position, mouse association, and visibility on all displays.
            unsafe {
                if let Some((edge, pos_norm)) = warp_to {
                    let (x, y) = display_bounds().entry_point(edge, pos_norm);
                    CGWarpMouseCursorPosition(CGPoint {
                        x: f64::from(x),
                        y: f64::from(y),
                    });
                }
                CGAssociateMouseAndMouseCursorPosition(true);
                for d in displays {
                    CGDisplayShowCursor(d);
                }
            }
        }
    }
}

extern "C" fn tap_callback(
    _proxy: CGEventTapProxy,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() {
        return event;
    }
    // SAFETY: `user_info` points to an `Arc<TapShared>` kept alive for the run loop's lifetime.
    let shared = unsafe { &*(user_info as *const TapShared) };

    if event_type == KCG_EVENT_TAP_DISABLED_BY_TIMEOUT
        || event_type == KCG_EVENT_TAP_DISABLED_BY_USER_INPUT
    {
        let port = *shared.tap_port.lock().unwrap();
        if port != 0 {
            // SAFETY: Valid CFMachPortRef owned by the tap thread.
            unsafe { CGEventTapEnable(port as CFMachPortRef, true) };
        }
        return event;
    }

    if event.is_null() {
        return event;
    }

    // Ignore events injected by our own client emulator.
    // SAFETY: Valid CGEventRef from callback.
    if unsafe { CGEventGetIntegerValueField(event, KCG_EVENT_SOURCE_USER_DATA) }
        == HEXA_KVM_EVENT_MARKER
    {
        return event;
    }

    let remote = shared.remote_active.load(Ordering::SeqCst);

    if !remote {
        if matches!(
            event_type,
            KCG_EVENT_MOUSE_MOVED
                | KCG_EVENT_LEFT_MOUSE_DRAGGED
                | KCG_EVENT_RIGHT_MOUSE_DRAGGED
                | KCG_EVENT_OTHER_MOUSE_DRAGGED
        ) {
            if shared.last_exit.lock().unwrap().elapsed() < Duration::from_millis(ENTRY_COOLDOWN_MS)
            {
                return event;
            }
            // SAFETY: Valid CGEventRef from callback.
            let (loc, dx, dy) = unsafe {
                (
                    CGEventGetLocation(event),
                    CGEventGetIntegerValueField(event, KCG_MOUSE_EVENT_DELTA_X) as i32,
                    CGEventGetIntegerValueField(event, KCG_MOUSE_EVENT_DELTA_Y) as i32,
                )
            };
            let edges = *shared.enabled_edges.lock().unwrap();
            let bounds = shared.bounds();
            if let Some((edge, pos_norm)) =
                bounds.detect_edge_cross(loc.x.round() as i32, loc.y.round() as i32, dx, dy, edges)
            {
                shared.set_remote(true, None);
                let _ = shared.tx.send(CaptureEvent::EdgeCrossed { edge, pos_norm });
                // SAFETY: Nullify and drop event so host apps never see it.
                unsafe { CGEventSetType(event, KCG_EVENT_NULL) };
                return std::ptr::null_mut();
            }
        }
        return event;
    }

    // Remote mode active: forward event and swallow locally.
    match event_type {
        KCG_EVENT_MOUSE_MOVED
        | KCG_EVENT_LEFT_MOUSE_DRAGGED
        | KCG_EVENT_RIGHT_MOUSE_DRAGGED
        | KCG_EVENT_OTHER_MOUSE_DRAGGED => {
            // SAFETY: Valid CGEventRef from callback.
            let (loc, dx, dy) = unsafe {
                (
                    CGEventGetLocation(event),
                    CGEventGetIntegerValueField(event, KCG_MOUSE_EVENT_DELTA_X) as i32,
                    CGEventGetIntegerValueField(event, KCG_MOUSE_EVENT_DELTA_Y) as i32,
                )
            };
            // If macOS re-associated the cursor behind our back (e.g. focus shift), re-park & decouple.
            let (px, py) = *shared.park_pos.lock().unwrap();
            if (loc.x.round() as i32 - px).abs() > 2 || (loc.y.round() as i32 - py).abs() > 2 {
                // SAFETY: Re-locks background cursor control and parks cursor invisibly.
                unsafe {
                    CGWarpMouseCursorPosition(CGPoint {
                        x: f64::from(px),
                        y: f64::from(py),
                    });
                    CGAssociateMouseAndMouseCursorPosition(false);
                }
            }
            if dx != 0 || dy != 0 {
                let _ = shared
                    .tx
                    .send(CaptureEvent::Input(InputEvent::MouseMove { dx, dy }));
            }
        }
        KCG_EVENT_LEFT_MOUSE_DOWN => {
            let _ = shared.tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            }));
        }
        KCG_EVENT_LEFT_MOUSE_UP => {
            let _ = shared.tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            }));
        }
        KCG_EVENT_RIGHT_MOUSE_DOWN => {
            let _ = shared.tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: true,
            }));
        }
        KCG_EVENT_RIGHT_MOUSE_UP => {
            let _ = shared.tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: false,
            }));
        }
        KCG_EVENT_OTHER_MOUSE_DOWN | KCG_EVENT_OTHER_MOUSE_UP => {
            // SAFETY: Valid CGEventRef from callback.
            let btn_num =
                unsafe { CGEventGetIntegerValueField(event, KCG_MOUSE_EVENT_BUTTON_NUMBER) };
            let button = match btn_num {
                2 => Some(MouseButton::Middle),
                3 => Some(MouseButton::Back),
                4 => Some(MouseButton::Forward),
                _ => None,
            };
            if let Some(button) = button {
                let _ = shared.tx.send(CaptureEvent::Input(InputEvent::MouseButton {
                    button,
                    pressed: event_type == KCG_EVENT_OTHER_MOUSE_DOWN,
                }));
            }
        }
        KCG_EVENT_SCROLL_WHEEL => {
            // SAFETY: Valid CGEventRef from callback.
            let (dy, dx) = unsafe {
                (
                    CGEventGetIntegerValueField(event, KCG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1)
                        .clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16,
                    CGEventGetIntegerValueField(event, KCG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2)
                        .clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16,
                )
            };
            if dx != 0 || dy != 0 {
                let _ = shared
                    .tx
                    .send(CaptureEvent::Input(InputEvent::MouseScroll { dx, dy }));
            }
        }
        KCG_EVENT_KEY_DOWN | KCG_EVENT_KEY_UP => {
            // SAFETY: Valid CGEventRef from callback.
            let (keycode, flags) = unsafe {
                (
                    CGEventGetIntegerValueField(event, KCG_KEYBOARD_EVENT_KEYCODE) as u16,
                    CGEventGetFlags(event),
                )
            };
            let pressed = event_type == KCG_EVENT_KEY_DOWN;
            if let Some(evdev) = macos_to_evdev(keycode) {
                let ctrl = (flags & FLAG_CONTROL) != 0;
                let alt = (flags & FLAG_ALTERNATE) != 0;
                let shift = (flags & FLAG_SHIFT) != 0;
                let meta = (flags & FLAG_COMMAND) != 0;
                let custom_hit = (*shared.pause_hotkey.lock().unwrap())
                    .is_some_and(|hk| hk.matches(evdev, ctrl, alt, shift, meta));
                let failsafe_hit = evdev == EVDEV_ESC && ctrl && alt;
                if pressed && (custom_hit || failsafe_hit) {
                    shared.set_remote(false, None);
                    let _ = shared.tx.send(CaptureEvent::EmergencyRelease);
                    // SAFETY: Swallow the escape chord itself.
                    unsafe { CGEventSetType(event, KCG_EVENT_NULL) };
                    return std::ptr::null_mut();
                }
                let _ = shared
                    .tx
                    .send(CaptureEvent::Input(InputEvent::Key { evdev, pressed }));
            }
        }
        KCG_EVENT_FLAGS_CHANGED => {
            // SAFETY: Valid CGEventRef from callback.
            let (keycode, flags) = unsafe {
                (
                    CGEventGetIntegerValueField(event, KCG_KEYBOARD_EVENT_KEYCODE) as u16,
                    CGEventGetFlags(event),
                )
            };
            let mut prev = shared.mod_flags.lock().unwrap();
            let mask = modifier_mask_for_cg_key(keycode);
            let pressed = if mask != 0 {
                (flags & mask) != 0
            } else {
                flags > *prev
            };
            *prev = flags;
            drop(prev);
            if let Some(evdev) = macos_to_evdev(keycode) {
                let _ = shared
                    .tx
                    .send(CaptureEvent::Input(InputEvent::Key { evdev, pressed }));
            }
        }
        _ => {}
    }

    // SAFETY: Nullify event type and return NULL so macOS apps never receive swallowed remote input.
    unsafe { CGEventSetType(event, KCG_EVENT_NULL) };
    std::ptr::null_mut()
}

fn modifier_mask_for_cg_key(cg_key: u16) -> u64 {
    match cg_key {
        0x38 | 0x3C => FLAG_SHIFT,
        0x3B | 0x3E => FLAG_CONTROL,
        0x3A | 0x3D => FLAG_ALTERNATE,
        0x37 | 0x36 => FLAG_COMMAND,
        0x39 => FLAG_ALPHA_SHIFT,
        _ => 0,
    }
}

pub struct HostCaptureImpl {
    shared: Arc<TapShared>,
}

impl HostCaptureImpl {
    pub fn start(
        enabled_edges: [bool; 4],
        pause_hotkey: Option<HotkeyChord>,
        tx: mpsc::Sender<CaptureEvent>,
    ) -> Result<Self> {
        enable_background_cursor_control();
        let initial_bounds = display_bounds();
        let shared = Arc::new(TapShared {
            enabled_edges: Mutex::new(enabled_edges),
            pause_hotkey: Mutex::new(pause_hotkey),
            remote_active: AtomicBool::new(false),
            last_exit: Mutex::new(Instant::now() - Duration::from_secs(5)),
            cached_bounds: Mutex::new((initial_bounds, Instant::now())),
            park_pos: Mutex::new(initial_bounds.center()),
            hidden_displays: Mutex::new(Vec::new()),
            tap_port: Mutex::new(0),
            run_loop: Mutex::new(0),
            tx: tx.clone(),
            mod_flags: Mutex::new(0),
        });
        let (init_tx, init_rx) = mpsc::channel::<Result<()>>();
        let bg = Arc::clone(&shared);
        thread::Builder::new()
            .name("kvm-macos-tap".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                // Capture all input events (including trackpad gestures/pressure) so nothing leaks
                // to macOS while controlling a remote PC.
                let mask: u64 = u64::MAX;
                let user_ptr = Arc::as_ptr(&bg) as *mut c_void;
                // SAFETY: `bg` stays alive until after `CFRunLoopRun()` exits.
                let port = unsafe {
                    CGEventTapCreate(
                        KCG_SESSION_EVENT_TAP,
                        KCG_HEAD_INSERT_EVENT_TAP,
                        KCG_EVENT_TAP_OPTION_DEFAULT,
                        mask,
                        tap_callback,
                        user_ptr,
                    )
                };
                if port.is_null() {
                    let _ = init_tx.send(Err(anyhow::anyhow!(
                        "Could not create macOS CGEventTap (check Accessibility & Input Monitoring permissions)"
                    )));
                    return;
                }
                // SAFETY: Valid CFMachPortRef created above.
                let source = unsafe { CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0) };
                if source.is_null() {
                    // SAFETY: Releases port on setup failure.
                    unsafe { CFRelease(port) };
                    let _ = init_tx.send(Err(anyhow::anyhow!("Failed to create CFRunLoopSource")));
                    return;
                }
                // SAFETY: Valid run loop and source on current thread.
                unsafe {
                    let rl = CFRunLoopGetCurrent();
                    *bg.tap_port.lock().unwrap() = port as usize;
                    *bg.run_loop.lock().unwrap() = rl as usize;
                    CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
                    CGEventTapEnable(port, true);
                }
                let _ = init_tx.send(Ok(()));
                // SAFETY: Runs until `CFRunLoopStop` is invoked in `Stop`/`Drop`.
                unsafe {
                    CFRunLoopRun();
                    bg.set_remote(false, None);
                    CGEventTapEnable(port, false);
                    *bg.run_loop.lock().unwrap() = 0;
                    *bg.tap_port.lock().unwrap() = 0;
                    CFRelease(source);
                    CFRelease(port);
                }
            })?;

        match init_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self { shared }),
            Ok(Err(e)) => Err(e),
            Err(_) => bail!("Timed out initializing macOS event tap"),
        }
    }

    pub fn send(&self, cmd: CaptureCmd) {
        match cmd {
            CaptureCmd::SetEnabledEdges(edges) => {
                *self.shared.enabled_edges.lock().unwrap() = edges;
            }
            CaptureCmd::SetPauseHotkey(hk) => {
                *self.shared.pause_hotkey.lock().unwrap() = hk;
            }
            CaptureCmd::EnterRemote => {
                self.shared.set_remote(true, None);
            }
            CaptureCmd::ExitRemote { edge, pos_norm } => {
                self.shared.set_remote(false, edge.map(|e| (e, pos_norm)));
            }
            CaptureCmd::Stop => {
                self.shared.set_remote(false, None);
                let rl = *self.shared.run_loop.lock().unwrap();
                if rl != 0 {
                    // SAFETY: Valid CFRunLoopRef owned by the tap thread.
                    unsafe { CFRunLoopStop(rl as CFRunLoopRef) };
                }
            }
        }
    }
}

impl Drop for HostCaptureImpl {
    fn drop(&mut self) {
        self.send(CaptureCmd::Stop);
    }
}

pub struct ClientEmulatorImpl {
    pos_x: f64,
    pos_y: f64,
    held_buttons: HashSet<u8>,
    held_keys: HashSet<u16>,
    mod_flags: u64,
}

impl ClientEmulatorImpl {
    pub fn new() -> Result<Self> {
        let (cx, cy) = display_bounds().center();
        Ok(Self {
            pos_x: f64::from(cx),
            pos_y: f64::from(cy),
            held_buttons: HashSet::new(),
            held_keys: HashSet::new(),
            mod_flags: 0,
        })
    }

    pub fn enter(&mut self, entry_edge: ScreenEdge, pos_norm: u16) {
        let (x, y) = display_bounds().entry_point(entry_edge, pos_norm);
        self.pos_x = f64::from(x);
        self.pos_y = f64::from(y);
        // SAFETY: Warps cursor to entry edge point.
        unsafe {
            CGWarpMouseCursorPosition(CGPoint {
                x: self.pos_x,
                y: self.pos_y,
            });
        }
        self.post_mouse(KCG_EVENT_MOUSE_MOVED, 0);
    }

    pub fn apply(&mut self, event: InputEvent, return_edge: Option<ScreenEdge>) -> Option<u16> {
        match event {
            InputEvent::MouseMove { dx, dy } => {
                let bounds = display_bounds();
                if let Some(edge) = return_edge
                    && let Some(norm) = bounds.detect_return_cross(
                        self.pos_x.round() as i32,
                        self.pos_y.round() as i32,
                        dx,
                        dy,
                        edge,
                    )
                {
                    return Some(norm);
                }
                let (nx, ny) = bounds.clamp(
                    (self.pos_x + f64::from(dx)).round() as i32,
                    (self.pos_y + f64::from(dy)).round() as i32,
                );
                self.pos_x = f64::from(nx);
                self.pos_y = f64::from(ny);
                let ev_type = if self.held_buttons.contains(&(MouseButton::Left as u8)) {
                    KCG_EVENT_LEFT_MOUSE_DRAGGED
                } else if self.held_buttons.contains(&(MouseButton::Right as u8)) {
                    KCG_EVENT_RIGHT_MOUSE_DRAGGED
                } else if !self.held_buttons.is_empty() {
                    KCG_EVENT_OTHER_MOUSE_DRAGGED
                } else {
                    KCG_EVENT_MOUSE_MOVED
                };
                self.post_mouse(ev_type, 0);
            }
            InputEvent::MouseButton { button, pressed } => {
                if pressed {
                    self.held_buttons.insert(button as u8);
                } else {
                    self.held_buttons.remove(&(button as u8));
                }
                let (ev_type, cg_btn) = match (button, pressed) {
                    (MouseButton::Left, true) => (KCG_EVENT_LEFT_MOUSE_DOWN, 0),
                    (MouseButton::Left, false) => (KCG_EVENT_LEFT_MOUSE_UP, 0),
                    (MouseButton::Right, true) => (KCG_EVENT_RIGHT_MOUSE_DOWN, 1),
                    (MouseButton::Right, false) => (KCG_EVENT_RIGHT_MOUSE_UP, 1),
                    (MouseButton::Middle, true) => (KCG_EVENT_OTHER_MOUSE_DOWN, 2),
                    (MouseButton::Middle, false) => (KCG_EVENT_OTHER_MOUSE_UP, 2),
                    (MouseButton::Back, true) => (KCG_EVENT_OTHER_MOUSE_DOWN, 3),
                    (MouseButton::Back, false) => (KCG_EVENT_OTHER_MOUSE_UP, 3),
                    (MouseButton::Forward, true) => (KCG_EVENT_OTHER_MOUSE_DOWN, 4),
                    (MouseButton::Forward, false) => (KCG_EVENT_OTHER_MOUSE_UP, 4),
                };
                self.post_mouse(ev_type, cg_btn);
            }
            InputEvent::MouseScroll { dx, dy } => {
                // SAFETY: Creates and posts CoreGraphics scroll wheel event, then releases it.
                unsafe {
                    let ev = CGEventCreateScrollWheelEvent(
                        std::ptr::null_mut(),
                        KCG_SCROLL_UNIT_LINE,
                        2,
                        i32::from(dy),
                        i32::from(dx),
                    );
                    if !ev.is_null() {
                        CGEventSetIntegerValueField(
                            ev,
                            KCG_EVENT_SOURCE_USER_DATA,
                            HEXA_KVM_EVENT_MARKER,
                        );
                        CGEventPost(KCG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
            }
            InputEvent::Key { evdev, pressed } => {
                self.update_modifier_flags(evdev, pressed);
                if pressed {
                    self.held_keys.insert(evdev);
                } else {
                    self.held_keys.remove(&evdev);
                }
                if let Some(cg_key) = evdev_to_macos(evdev) {
                    self.post_key(cg_key, pressed);
                }
            }
        }
        None
    }

    pub fn release_all(&mut self) {
        let keys: Vec<u16> = self.held_keys.drain().collect();
        self.mod_flags = 0;
        for evdev in keys {
            if let Some(cg_key) = evdev_to_macos(evdev) {
                self.post_key(cg_key, false);
            }
        }
        let buttons: Vec<u8> = self.held_buttons.drain().collect();
        for b in buttons {
            if let Some(btn) = MouseButton::from_u8(b) {
                let (ev_type, cg_btn) = match btn {
                    MouseButton::Left => (KCG_EVENT_LEFT_MOUSE_UP, 0),
                    MouseButton::Right => (KCG_EVENT_RIGHT_MOUSE_UP, 1),
                    MouseButton::Middle => (KCG_EVENT_OTHER_MOUSE_UP, 2),
                    MouseButton::Back => (KCG_EVENT_OTHER_MOUSE_UP, 3),
                    MouseButton::Forward => (KCG_EVENT_OTHER_MOUSE_UP, 4),
                };
                self.post_mouse(ev_type, cg_btn);
            }
        }
    }

    fn update_modifier_flags(&mut self, evdev: u16, pressed: bool) {
        let mask = match evdev {
            EVDEV_LSHIFT | EVDEV_RSHIFT => FLAG_SHIFT,
            EVDEV_LCTRL | EVDEV_RCTRL => FLAG_CONTROL,
            EVDEV_LALT | EVDEV_RALT => FLAG_ALTERNATE,
            EVDEV_LMETA | EVDEV_RMETA => FLAG_COMMAND,
            EVDEV_CAPSLOCK => FLAG_ALPHA_SHIFT,
            _ => 0,
        };
        if mask != 0 {
            if pressed {
                self.mod_flags |= mask;
            } else {
                self.mod_flags &= !mask;
            }
        }
    }

    fn post_mouse(&self, ev_type: u32, cg_btn: u32) {
        // SAFETY: Creates, tags, posts, and releases a CGEvent.
        unsafe {
            let ev = CGEventCreateMouseEvent(
                std::ptr::null_mut(),
                ev_type,
                CGPoint {
                    x: self.pos_x,
                    y: self.pos_y,
                },
                cg_btn,
            );
            if !ev.is_null() {
                CGEventSetFlags(ev, self.mod_flags);
                CGEventSetIntegerValueField(ev, KCG_EVENT_SOURCE_USER_DATA, HEXA_KVM_EVENT_MARKER);
                CGEventPost(KCG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    fn post_key(&self, cg_key: u16, pressed: bool) {
        // SAFETY: Creates, tags, posts, and releases a CGEvent.
        unsafe {
            let ev = CGEventCreateKeyboardEvent(std::ptr::null_mut(), cg_key, pressed);
            if !ev.is_null() {
                CGEventSetFlags(ev, self.mod_flags);
                CGEventSetIntegerValueField(ev, KCG_EVENT_SOURCE_USER_DATA, HEXA_KVM_EVENT_MARKER);
                CGEventPost(KCG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }
}
