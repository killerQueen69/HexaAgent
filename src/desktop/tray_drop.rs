//! macOS menu bar drag-and-drop target, ephemeral tray drop panel helper, and keep-open menu view.
//!
//! When a plugin enables tray drop, a click-transparent `NSView` is attached to the
//! `NSStatusItem` button. Dragging files or folders onto the menu bar icon spawns an ephemeral
//! `hexa-agent --tray-drop-panel` subprocess that owns the floating `NSPanel` drop area. When the
//! drop completes or cancels, the helper process exits immediately so macOS reclaims 100% of the
//! panel's `Malloc Small` / `CoreUI` / `Metal` pages without inflating the long-lived daemon.
use super::dialog_canvas::{Canvas, Palette, macos_accent_color, paint_tray_drop_panel};
use block2::RcBlock;
use objc2::{
    DeclaredClass, MainThreadOnly, class, define_class, msg_send,
    rc::{Allocated, Retained},
    runtime::{AnyObject, ProtocolObject},
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSAutoresizingMaskOptions, NSBackingStoreType,
    NSBezierPath, NSColor, NSDragOperation, NSDraggingDestination, NSDraggingInfo, NSEvent,
    NSEventType, NSPanel, NSPasteboard, NSPasteboardTypeFileURL, NSScreen, NSTrackingArea,
    NSTrackingAreaOptions, NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::CGSize;
use objc2_foundation::{
    MainThreadMarker, NSArray, NSDictionary, NSObjectProtocol, NSPoint, NSPointInRect, NSRect,
    NSSize, NSString, NSTimer, NSURL, NSUserDefaults,
};
use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    io::{BufRead, BufReader, Write},
    process::{ChildStdin, Command, ExitCode, Stdio},
    ptr::{self, NonNull},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tao::window::Theme;

const DROP_PANEL_WIDTH: f64 = 264.0;
const DROP_PANEL_HEIGHT: f64 = 160.0;
const DROP_PANEL_CORNER_RADIUS: f64 = 12.0;
const SCREEN_EDGE_MARGIN: f64 = 8.0;
const NS_POPUP_MENU_WINDOW_LEVEL: isize = 101;
const DISMISS_GRACE_SECS: f64 = 0.32;
const HELPER_EXIT_GRACE_SECS: f64 = 0.20;
const HELPER_WATCHDOG_SECS: f64 = 0.25;
const POPUP_MENU_DELAY_SECS: f64 = 0.05;

// ---------------------------------------------------------------------------
// Parent-side status bar drop view & ephemeral helper manager (zero NSPanel)
// ---------------------------------------------------------------------------

struct DropHelper {
    stdin: Option<ChildStdin>,
    panel_hovered: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    #[cfg(has_ui_probe)]
    pid: u32,
}

impl DropHelper {
    fn close(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"QUIT\n");
            let _ = stdin.flush();
        }
    }
}

impl Drop for DropHelper {
    fn drop(&mut self) {
        self.close();
    }
}

struct DropState {
    enabled: bool,
    status_hovered: bool,
    drag_item_count: usize,
    dismiss_gen: u64,
    helper: Option<DropHelper>,
    status_item: Retained<AnyObject>,
    on_drop: Arc<dyn Fn(Vec<String>) + Send + Sync>,
}

struct StatusDropIvars {
    state: Rc<RefCell<DropState>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = StatusDropIvars]
    struct HexaStatusDropView;

    unsafe impl NSObjectProtocol for HexaStatusDropView {}

    impl HexaStatusDropView {
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> *mut NSView {
            // Only intercept hit-testing while a drag is in progress (mouse button held and not a
            // fresh click). Idle hover/tooltips and left/right clicks pass straight through to
            // `NSStatusBarButton` so native menu opening works across all displays/Spaces.
            if NSEvent::pressedMouseButtons() == 0 {
                return std::ptr::null_mut();
            }
            let mtm = self.mtm();
            if let Some(ev) = NSApplication::sharedApplication(mtm).currentEvent()
                && matches!(
                    ev.r#type(),
                    NSEventType::LeftMouseDown
                        | NSEventType::RightMouseDown
                        | NSEventType::OtherMouseDown
                )
            {
                return std::ptr::null_mut();
            }
            // SAFETY: Standard `[super hitTest:]` call on main thread.
            unsafe { msg_send![super(self), hitTest: point] }
        }
    }

    unsafe impl NSDraggingDestination for HexaStatusDropView {
        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            let paths = extract_file_paths(sender);
            if paths.is_empty() {
                return NSDragOperation::None;
            }
            let state_rc = Rc::clone(&self.ivars().state);
            {
                let mut st = state_rc.borrow_mut();
                if !st.enabled {
                    return NSDragOperation::None;
                }
                st.status_hovered = true;
                st.drag_item_count = paths.len();
                st.dismiss_gen = st.dismiss_gen.wrapping_add(1);
            }
            ensure_drop_helper(&state_rc, self.mtm());
            NSDragOperation::Copy
        }

        #[unsafe(method(draggingUpdated:))]
        fn dragging_updated(&self, _sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            let st = self.ivars().state.borrow();
            if st.enabled && st.drag_item_count > 0 {
                NSDragOperation::Copy
            } else {
                NSDragOperation::None
            }
        }

        #[unsafe(method(draggingExited:))]
        fn dragging_exited(&self, _sender: Option<&ProtocolObject<dyn NSDraggingInfo>>) {
            let state_rc = Rc::clone(&self.ivars().state);
            {
                let mut st = state_rc.borrow_mut();
                st.status_hovered = false;
            }
            schedule_dismiss(state_rc);
        }

        #[unsafe(method(prepareForDragOperation:))]
        fn prepare_for_drag_operation(
            &self,
            _sender: &ProtocolObject<dyn NSDraggingInfo>,
        ) -> bool {
            self.ivars().state.borrow().enabled
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag_operation(
            &self,
            sender: &ProtocolObject<dyn NSDraggingInfo>,
        ) -> bool {
            let paths = extract_file_paths(sender);
            let callback = {
                let mut st = self.ivars().state.borrow_mut();
                stop_helper_now(&mut st);
                if st.enabled && !paths.is_empty() {
                    Some(Arc::clone(&st.on_drop))
                } else {
                    None
                }
            };
            if let Some(cb) = callback {
                cb(paths);
                true
            } else {
                false
            }
        }

        #[unsafe(method(draggingEnded:))]
        fn dragging_ended(&self, _sender: &ProtocolObject<dyn NSDraggingInfo>) {
            let state_rc = Rc::clone(&self.ivars().state);
            let panel_hovered = state_rc
                .borrow()
                .helper
                .as_ref()
                .is_some_and(|h| h.panel_hovered.load(Ordering::SeqCst));
            if !panel_hovered {
                stop_helper_now(&mut state_rc.borrow_mut());
            } else {
                schedule_dismiss(state_rc);
            }
        }
    }
);

pub(super) struct MacTrayDrop {
    state: Rc<RefCell<DropState>>,
    status_view: Option<Retained<HexaStatusDropView>>,
}

impl MacTrayDrop {
    pub(super) fn new(
        status_item: Retained<AnyObject>,
        on_drop: impl Fn(Vec<String>) + Send + Sync + 'static,
    ) -> Self {
        let state = Rc::new(RefCell::new(DropState {
            enabled: false,
            status_hovered: false,
            drag_item_count: 0,
            dismiss_gen: 0,
            helper: None,
            status_item,
            on_drop: Arc::new(on_drop),
        }));
        Self {
            state,
            status_view: None,
        }
    }

    pub(super) fn set_enabled(&mut self, enabled: bool) {
        let already = self.state.borrow().enabled;
        if already == enabled {
            return;
        }
        self.state.borrow_mut().enabled = enabled;
        if enabled {
            self.attach_status_view();
        } else {
            self.detach_all();
        }
    }

    fn attach_status_view(&mut self) {
        if self.status_view.is_some() {
            return;
        }
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let status_item = self.state.borrow().status_item.clone();
        // SAFETY: Called on main thread; `status_item` is a live `NSStatusItem` whose `button`
        // is an `NSStatusBarButton` (`NSView` subclass).
        unsafe {
            let button: *mut NSView = msg_send![&*status_item, button];
            let Some(button_ref) = button.as_ref() else {
                return;
            };
            let bounds = button_ref.bounds();
            let alloc = mtm
                .alloc::<HexaStatusDropView>()
                .set_ivars(StatusDropIvars {
                    state: Rc::clone(&self.state),
                });
            let view: Retained<HexaStatusDropView> = msg_send![super(alloc), initWithFrame: bounds];
            view.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable,
            );
            let types = NSArray::from_slice(&[NSPasteboardTypeFileURL]);
            view.registerForDraggedTypes(&types);
            button_ref.addSubview(&view);
            self.status_view = Some(view);
        }
    }

    fn detach_all(&mut self) {
        if let Some(view) = self.status_view.take() {
            view.unregisterDraggedTypes();
            view.removeFromSuperview();
        }
        let mut st = self.state.borrow_mut();
        stop_helper_now(&mut st);
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_status(&self) -> (bool, bool, Option<u32>, bool) {
        let st = self.state.borrow();
        let (alive, pid, hovered) = match &st.helper {
            Some(h) => (
                h.alive.load(Ordering::SeqCst),
                Some(h.pid),
                h.panel_hovered.load(Ordering::SeqCst),
            ),
            None => (false, None, false),
        };
        (st.enabled, alive, pid, hovered)
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_open_helper(
        &self,
        count: usize,
        hovered: bool,
        keep_open: bool,
    ) -> Result<(u32, f64, f64, f64, f64), String> {
        let mtm = MainThreadMarker::new().ok_or("not on main thread")?;
        let frame = {
            let mut st = self.state.borrow_mut();
            if !st.enabled {
                return Err("tray drop is not enabled".into());
            }
            st.status_hovered = true;
            st.drag_item_count = count.max(1);
            st.dismiss_gen = st.dismiss_gen.wrapping_add(1);
            compute_panel_frame(&st.status_item, mtm)
        };
        ensure_drop_helper_inner(&self.state, mtm, keep_open);
        let mut st = self.state.borrow_mut();
        let helper = st
            .helper
            .as_mut()
            .ok_or("failed to spawn tray drop panel helper")?;
        if hovered && let Some(stdin) = helper.stdin.as_mut() {
            let _ = stdin.write_all(b"HOVER 1\n");
            let _ = stdin.flush();
        }
        Ok((
            helper.pid,
            frame.origin.x,
            frame.origin.y,
            frame.size.width,
            frame.size.height,
        ))
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_send_helper(&self, line: &str) -> Result<(), String> {
        let mut st = self.state.borrow_mut();
        let helper = st
            .helper
            .as_mut()
            .filter(|h| h.alive.load(Ordering::SeqCst))
            .ok_or("tray drop helper not running")?;
        let stdin = helper.stdin.as_mut().ok_or("helper stdin closed")?;
        writeln!(stdin, "{line}").map_err(|e| format!("helper write failed: {e}"))?;
        stdin
            .flush()
            .map_err(|e| format!("helper flush failed: {e}"))
    }

    #[cfg(has_ui_probe)]
    pub(super) fn probe_close_helper(&self) -> bool {
        let mut st = self.state.borrow_mut();
        let had = st
            .helper
            .as_ref()
            .is_some_and(|h| h.alive.load(Ordering::SeqCst));
        stop_helper_now(&mut st);
        had
    }
}

impl Drop for MacTrayDrop {
    fn drop(&mut self) {
        self.state.borrow_mut().enabled = false;
        self.detach_all();
    }
}

/// Programmatically open the native `NSStatusItem` menu after a short delay so AppKit finishes
/// tearing down the drag session before entering modal menu tracking.
pub(super) fn pop_up_status_menu(status_item: Retained<AnyObject>) {
    let block = RcBlock::new(move |_timer: NonNull<NSTimer>| {
        // SAFETY: Timer fires on the main run loop; `status_item` is retained by the block.
        unsafe {
            let button: *mut AnyObject = msg_send![&*status_item, button];
            if !button.is_null() {
                let _: () = msg_send![button, highlight: false];
                let nil: *const AnyObject = std::ptr::null();
                let _: () = msg_send![button, performClick: nil];
            }
        }
    });
    // SAFETY: Scheduled on the main run loop; non-repeating timer releases block after firing.
    unsafe {
        let _ = NSTimer::scheduledTimerWithTimeInterval_repeats_block(
            POPUP_MENU_DELAY_SECS,
            false,
            &block,
        );
    }
}

#[cfg(has_ui_probe)]
pub(super) fn cancel_status_menu(status_item: &AnyObject) {
    // SAFETY: Called on main thread; `status_item` is a live `NSStatusItem`.
    unsafe {
        let menu: *mut AnyObject = msg_send![status_item, menu];
        if !menu.is_null() {
            let _: () = msg_send![menu, cancelTrackingWithoutAnimation];
        }
    }
}

#[cfg(has_ui_probe)]
pub(super) fn schedule_cancel_status_menu(status_item: Retained<AnyObject>, delay_ms: u64) {
    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        static NSRunLoopCommonModes: *const AnyObject;
    }

    let delay_secs = POPUP_MENU_DELAY_SECS + (delay_ms as f64 / 1000.0);
    let block = RcBlock::new(move |_timer: NonNull<NSTimer>| {
        cancel_status_menu(&status_item);
    });
    // SAFETY: Adds a one-shot timer to `NSRunLoopCommonModes` on the main run loop so it fires
    // even while AppKit is inside modal `NSEventTrackingRunLoopMode` for an open `NSMenu`.
    unsafe {
        let timer = NSTimer::timerWithTimeInterval_repeats_block(delay_secs, false, &block);
        let rl: *mut AnyObject = msg_send![class!(NSRunLoop), mainRunLoop];
        let _: () = msg_send![rl, addTimer: &*timer, forMode: NSRunLoopCommonModes];
    }
}

fn ensure_drop_helper(state_rc: &Rc<RefCell<DropState>>, mtm: MainThreadMarker) {
    ensure_drop_helper_inner(state_rc, mtm, false);
}

fn ensure_drop_helper_inner(
    state_rc: &Rc<RefCell<DropState>>,
    mtm: MainThreadMarker,
    keep_open: bool,
) {
    let mut st = state_rc.borrow_mut();
    if !st.enabled {
        return;
    }
    set_button_highlight(&st.status_item, true);
    if st
        .helper
        .as_ref()
        .is_some_and(|h| h.alive.load(Ordering::SeqCst))
    {
        return;
    }
    st.helper = None;

    let frame = compute_panel_frame(&st.status_item, mtm);
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.arg(super::TRAY_DROP_PANEL_ARG)
        .arg(format!("{:.1}", frame.origin.x))
        .arg(format!("{:.1}", frame.origin.y))
        .arg(st.drag_item_count.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(has_ui_probe)]
    if keep_open {
        cmd.env("HEXA_DROP_PANEL_NO_WATCHDOG", "1");
    }
    #[cfg(not(has_ui_probe))]
    let _ = keep_open;
    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    #[cfg(has_ui_probe)]
    let pid = child.id();

    let stdin = child.stdin.take();
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    let panel_hovered = Arc::new(AtomicBool::new(false));
    let alive = Arc::new(AtomicBool::new(true));
    let on_drop = Arc::clone(&st.on_drop);

    let hovered_bg = Arc::clone(&panel_hovered);
    let alive_bg = Arc::clone(&alive);
    let _ = std::thread::Builder::new()
        .name("tray-drop-helper".into())
        .spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if line == "ENTER" {
                    hovered_bg.store(true, Ordering::SeqCst);
                } else if line == "EXIT" {
                    hovered_bg.store(false, Ordering::SeqCst);
                } else if let Some(json) = line.strip_prefix("DROP ")
                    && let Ok(paths) = serde_json::from_str::<Vec<String>>(json)
                    && !paths.is_empty()
                {
                    hovered_bg.store(false, Ordering::SeqCst);
                    on_drop(paths);
                }
            }
            hovered_bg.store(false, Ordering::SeqCst);
            let _ = child.wait();
            alive_bg.store(false, Ordering::SeqCst);
        });

    st.helper = Some(DropHelper {
        stdin,
        panel_hovered,
        alive,
        #[cfg(has_ui_probe)]
        pid,
    });
}

fn stop_helper_now(st: &mut DropState) {
    st.status_hovered = false;
    st.drag_item_count = 0;
    st.dismiss_gen = st.dismiss_gen.wrapping_add(1);
    if let Some(mut helper) = st.helper.take() {
        helper.close();
    }
    set_button_highlight(&st.status_item, false);
}

fn schedule_dismiss(state_rc: Rc<RefCell<DropState>>) {
    let expected_gen = state_rc.borrow().dismiss_gen;
    let block = RcBlock::new(move |_timer: NonNull<NSTimer>| {
        let mut st = state_rc.borrow_mut();
        if st.dismiss_gen != expected_gen || st.status_hovered {
            return;
        }
        let still_hovered = st.helper.as_ref().is_some_and(|h| {
            h.alive.load(Ordering::SeqCst) && h.panel_hovered.load(Ordering::SeqCst)
        });
        if still_hovered {
            // Re-check until cursor leaves the helper panel or the helper exits.
            drop(st);
            schedule_dismiss(Rc::clone(&state_rc));
            return;
        }
        stop_helper_now(&mut st);
    });
    // SAFETY: Scheduled on main run loop; one-shot timer.
    unsafe {
        let _ = NSTimer::scheduledTimerWithTimeInterval_repeats_block(
            DISMISS_GRACE_SECS,
            false,
            &block,
        );
    }
}

pub(super) fn extract_pasteboard_file_paths(pb: &NSPasteboard) -> Vec<String> {
    let Some(items) = pb.pasteboardItems() else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for item in items {
        // SAFETY: `NSPasteboardTypeFileURL` is a static AppKit pasteboard type constant.
        let raw = unsafe { item.stringForType(NSPasteboardTypeFileURL) };
        let Some(url_str) = raw else {
            continue;
        };
        let Some(url) = NSURL::URLWithString(&url_str) else {
            continue;
        };
        if !url.isFileURL() {
            continue;
        }
        // Resolve macOS Finder file-reference URLs (`file:///.file/id=...`) to POSIX paths.
        let resolved = url.filePathURL().unwrap_or(url);
        if let Some(path) = resolved.path() {
            let s = path.to_string();
            if !s.is_empty() {
                paths.push(s);
            }
        }
    }
    paths
}

fn extract_file_paths(sender: &ProtocolObject<dyn NSDraggingInfo>) -> Vec<String> {
    extract_pasteboard_file_paths(&sender.draggingPasteboard())
}

fn set_button_highlight(status_item: &AnyObject, highlighted: bool) {
    // SAFETY: Called on main thread; `button` is a standard `NSStatusBarButton`.
    unsafe {
        let button: *mut AnyObject = msg_send![status_item, button];
        if !button.is_null() {
            let _: () = msg_send![button, highlight: highlighted];
        }
    }
}

fn compute_panel_frame(status_item: &AnyObject, mtm: MainThreadMarker) -> NSRect {
    let mut anchor_x = 100.0;
    let mut anchor_y = 600.0;
    let mut visible = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 900.0));

    // SAFETY: Reads status button frame and screen geometry on main thread.
    unsafe {
        let button: *mut NSView = msg_send![status_item, button];
        if let Some(button_ref) = button.as_ref()
            && let Some(window) = button_ref.window()
        {
            let in_win = button_ref.convertRect_toView(button_ref.bounds(), None);
            let on_screen = window.convertRectToScreen(in_win);
            anchor_x = on_screen.origin.x + (on_screen.size.width - DROP_PANEL_WIDTH) * 0.5;
            anchor_y = on_screen.origin.y - DROP_PANEL_HEIGHT;
            if let Some(screen) = window.screen().or_else(|| NSScreen::mainScreen(mtm)) {
                visible = screen.visibleFrame();
            }
        } else if let Some(screen) = NSScreen::mainScreen(mtm) {
            visible = screen.visibleFrame();
            anchor_x =
                visible.origin.x + visible.size.width - DROP_PANEL_WIDTH - SCREEN_EDGE_MARGIN;
            anchor_y = visible.origin.y + visible.size.height - DROP_PANEL_HEIGHT;
        }
    }

    let min_x = visible.origin.x + SCREEN_EDGE_MARGIN;
    let max_x =
        (visible.origin.x + visible.size.width - DROP_PANEL_WIDTH - SCREEN_EDGE_MARGIN).max(min_x);
    let x = anchor_x.clamp(min_x, max_x);
    let y = anchor_y.max(visible.origin.y + SCREEN_EDGE_MARGIN);
    NSRect::new(
        NSPoint::new(x, y),
        NSSize::new(DROP_PANEL_WIDTH, DROP_PANEL_HEIGHT),
    )
}

// ---------------------------------------------------------------------------
// Ephemeral child subprocess (`hexa-agent --tray-drop-panel X Y COUNT`)
// ---------------------------------------------------------------------------

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    static kIOSurfaceWidth: *const c_void;
    static kIOSurfaceHeight: *const c_void;
    static kIOSurfaceBytesPerElement: *const c_void;
    static kIOSurfacePixelFormat: *const c_void;
    fn IOSurfaceCreate(properties: *const c_void) -> *mut c_void;
    fn IOSurfaceLock(buffer: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceUnlock(buffer: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceGetBaseAddress(buffer: *mut c_void) -> *mut c_void;
    fn IOSurfaceGetBytesPerRow(buffer: *mut c_void) -> usize;
    fn IOSurfaceIsInUse(buffer: *mut c_void) -> u8;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFNumberCreate(
        allocator: *const c_void,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

struct DropSurfacePool {
    width: u32,
    height: u32,
    surfaces: Vec<*mut c_void>,
    staging: Vec<u32>,
    content_layer: Option<Retained<AnyObject>>,
    canvas: Canvas,
    dark: bool,
    accent: u32,
}

impl DropSurfacePool {
    fn new(scale: f64) -> Self {
        let scale = if scale >= 1.5 { 2u32 } else { 1u32 };
        let width = (DROP_PANEL_WIDTH as u32) * scale;
        let height = (DROP_PANEL_HEIGHT as u32) * scale;
        let dark = macos_is_dark_mode();
        let accent = macos_accent_color(dark);
        let mut canvas = Canvas::new(
            DROP_PANEL_WIDTH as u32,
            DROP_PANEL_HEIGHT as u32,
            Palette::for_theme(if dark { Theme::Dark } else { Theme::Light }).background,
        );
        canvas.set_theme(if dark { Theme::Dark } else { Theme::Light });
        Self {
            width,
            height,
            surfaces: Vec::with_capacity(2),
            staging: Vec::new(),
            content_layer: None,
            canvas,
            dark,
            accent,
        }
    }

    /// Attach a dedicated flipped child `CALayer` so AppKit's layer-backed root view never
    /// clears `contents` during display/orderFront (mirrors `softbuffer`'s macOS backend).
    fn attach_layer(&mut self, view: &NSView, local_rect: NSRect, scale: f64) {
        let layer_scale = if scale >= 1.5 { 2.0f64 } else { 1.0f64 };
        // SAFETY: Called on main thread after `view` is installed as `panel.contentView`.
        unsafe {
            view.setWantsLayer(true);
            let root_layer: *mut AnyObject = msg_send![view, layer];
            if root_layer.is_null() {
                return;
            }
            let layer: Retained<AnyObject> = msg_send![class!(CALayer), new];
            let _: () = msg_send![&*layer, setAnchorPoint: NSPoint::new(0.0, 0.0)];
            let _: () = msg_send![&*layer, setGeometryFlipped: true];
            let _: () = msg_send![&*layer, setFrame: local_rect];
            let _: () = msg_send![&*layer, setCornerRadius: DROP_PANEL_CORNER_RADIUS];
            let _: () = msg_send![&*layer, setMasksToBounds: true];
            let _: () = msg_send![&*layer, setContentsScale: layer_scale];
            let _: () = msg_send![&*layer, setOpaque: true];
            let _: () = msg_send![root_layer, addSublayer: &*layer];
            self.content_layer = Some(layer);
        }
    }

    fn alloc_surface(&self) -> Option<*mut c_void> {
        const K_CF_NUMBER_SINT32_TYPE: isize = 3;
        let w = i32::try_from(self.width).ok()?;
        let h = i32::try_from(self.height).ok()?;
        let bpe: i32 = 4;
        let fmt: i32 = u32::from_be_bytes(*b"BGRA") as i32;
        // SAFETY: CoreFoundation and IOSurface creation with valid stack pointers and balanced CFRelease.
        unsafe {
            let vals = [
                CFNumberCreate(
                    ptr::null(),
                    K_CF_NUMBER_SINT32_TYPE,
                    (&w as *const i32).cast(),
                ),
                CFNumberCreate(
                    ptr::null(),
                    K_CF_NUMBER_SINT32_TYPE,
                    (&h as *const i32).cast(),
                ),
                CFNumberCreate(
                    ptr::null(),
                    K_CF_NUMBER_SINT32_TYPE,
                    (&bpe as *const i32).cast(),
                ),
                CFNumberCreate(
                    ptr::null(),
                    K_CF_NUMBER_SINT32_TYPE,
                    (&fmt as *const i32).cast(),
                ),
            ];
            if vals.iter().any(|v| v.is_null()) {
                for v in vals {
                    if !v.is_null() {
                        CFRelease(v);
                    }
                }
                return None;
            }
            let keys = [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfacePixelFormat,
            ];
            let dict = CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                vals.as_ptr(),
                keys.len() as isize,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            for v in vals {
                CFRelease(v);
            }
            if dict.is_null() {
                return None;
            }
            let surface = IOSurfaceCreate(dict);
            CFRelease(dict);
            (!surface.is_null()).then_some(surface)
        }
    }

    fn acquire(&mut self) -> Option<*mut c_void> {
        // Reuse an idle pooled IOSurface to keep memory bounded to at most 2x660 KiB.
        for &surf in &self.surfaces {
            // SAFETY: `surf` is a live `IOSurfaceRef` owned by `self.surfaces`.
            if unsafe { IOSurfaceIsInUse(surf) } == 0 {
                return Some(surf);
            }
        }
        if self.surfaces.len() < 2
            && let Some(surf) = self.alloc_surface()
        {
            self.surfaces.push(surf);
            return Some(surf);
        }
        self.surfaces.first().copied()
    }

    /// Paint the drop box in pure software directly into a locked `IOSurface` and assign it to
    /// our child `CALayer.contents`, avoiding AppKit `drawRect:` / `NSAttributedString` / Metal GPU init.
    fn present(&mut self, hovered: bool, count: usize) {
        let Some(surface) = self.acquire() else {
            return;
        };
        let Some(layer) = self.content_layer.as_ref() else {
            return;
        };
        let w = self.width as usize;
        let h = self.height as usize;
        // SAFETY: `surface` is a valid `IOSurfaceRef`; locked/unlocked around pixel writes.
        unsafe {
            if IOSurfaceLock(surface, 0, ptr::null_mut()) != 0 {
                return;
            }
            let base = IOSurfaceGetBaseAddress(surface).cast::<u8>();
            let stride = IOSurfaceGetBytesPerRow(surface);
            if !base.is_null() && stride == w * 4 {
                let pixels = std::slice::from_raw_parts_mut(base.cast::<u32>(), w * h);
                let dark = self.dark;
                let accent = self.accent;
                self.canvas
                    .render_into(pixels, self.width, self.height, |c| {
                        paint_drop_panel_software(c, dark, accent, hovered, count);
                    });
                for px in pixels.iter_mut() {
                    *px |= 0xFF00_0000;
                }
            } else if !base.is_null() && stride > w * 4 {
                // Handle 1x displays where `IOSurface` pads `width * 4` up to 64-byte alignment.
                self.staging.resize(w * h, 0);
                let dark = self.dark;
                let accent = self.accent;
                self.canvas
                    .render_into(&mut self.staging, self.width, self.height, |c| {
                        paint_drop_panel_software(c, dark, accent, hovered, count);
                    });
                for y in 0..h {
                    let dst = std::slice::from_raw_parts_mut(base.add(y * stride).cast::<u32>(), w);
                    let src = &self.staging[y * w..(y + 1) * w];
                    for (d, &s) in dst.iter_mut().zip(src) {
                        *d = s | 0xFF00_0000;
                    }
                }
            }
            IOSurfaceUnlock(surface, 0, ptr::null_mut());

            let _: () = msg_send![class!(CATransaction), begin];
            let _: () = msg_send![class!(CATransaction), setDisableActions: true];
            let _: () = msg_send![&**layer, setContents: surface as *const AnyObject];
            let _: () = msg_send![class!(CATransaction), commit];
        }
    }
}

impl Drop for DropSurfacePool {
    fn drop(&mut self) {
        if let Some(layer) = self.content_layer.take() {
            // SAFETY: Clears `CALayer.contents` on main thread before releasing pooled surfaces.
            unsafe {
                let nil: *const AnyObject = ptr::null();
                let _: () = msg_send![class!(CATransaction), begin];
                let _: () = msg_send![class!(CATransaction), setDisableActions: true];
                let _: () = msg_send![&*layer, setContents: nil];
                let _: () = msg_send![class!(CATransaction), commit];
            }
        }
        for surf in self.surfaces.drain(..) {
            // SAFETY: Balanced release for `IOSurfaceCreate` in `alloc_surface`.
            unsafe { CFRelease(surf) };
        }
    }
}

fn macos_is_dark_mode() -> bool {
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = NSString::from_str("AppleInterfaceStyle");
    defaults
        .stringForKey(&key)
        .is_some_and(|s| s.to_string().eq_ignore_ascii_case("Dark"))
}

struct HelperPanelState {
    hovered: bool,
    dropped: bool,
    count: usize,
    exit_gen: u64,
    panel: Option<Retained<NSPanel>>,
    surface: DropSurfacePool,
}

struct HelperPanelIvars {
    state: Rc<RefCell<HelperPanelState>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = HelperPanelIvars]
    struct HexaTrayDropPanelView;

    unsafe impl NSObjectProtocol for HexaTrayDropPanelView {}

    unsafe impl NSDraggingDestination for HexaTrayDropPanelView {
        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            let paths = extract_file_paths(sender);
            if paths.is_empty() {
                return NSDragOperation::None;
            }
            {
                let mut st = self.ivars().state.borrow_mut();
                st.hovered = true;
                st.count = paths.len();
                st.exit_gen = st.exit_gen.wrapping_add(1);
                let count = st.count;
                st.surface.present(true, count);
            }
            helper_emit("ENTER");
            NSDragOperation::Copy
        }

        #[unsafe(method(draggingUpdated:))]
        fn dragging_updated(
            &self,
            _sender: &ProtocolObject<dyn NSDraggingInfo>,
        ) -> NSDragOperation {
            NSDragOperation::Copy
        }

        #[unsafe(method(draggingExited:))]
        fn dragging_exited(&self, _sender: Option<&ProtocolObject<dyn NSDraggingInfo>>) {
            let state_rc = Rc::clone(&self.ivars().state);
            let expected_gen = {
                let mut st = state_rc.borrow_mut();
                st.hovered = false;
                st.exit_gen = st.exit_gen.wrapping_add(1);
                let count = st.count;
                st.surface.present(false, count);
                st.exit_gen
            };
            helper_emit("EXIT");
            schedule_helper_exit_if_unhovered(state_rc, expected_gen);
        }

        #[unsafe(method(prepareForDragOperation:))]
        fn prepare_for_drag_operation(&self, _sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            true
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag_operation(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            let paths = extract_file_paths(sender);
            {
                let mut st = self.ivars().state.borrow_mut();
                st.hovered = false;
                st.dropped = true;
                if let Some(panel) = &st.panel {
                    panel.orderOut(None);
                }
            }
            if !paths.is_empty()
                && let Ok(json) = serde_json::to_string(&paths)
            {
                helper_emit(&format!("DROP {json}"));
            }
            schedule_helper_exit_soon(0.04);
            !paths.is_empty()
        }

        #[unsafe(method(draggingEnded:))]
        fn dragging_ended(&self, _sender: &ProtocolObject<dyn NSDraggingInfo>) {
            schedule_helper_exit_soon(0.04);
        }
    }
);

pub(super) fn run_helper_panel(x: f64, y: f64, count: usize) -> ExitCode {
    let Some(mtm) = MainThreadMarker::new() else {
        return ExitCode::FAILURE;
    };

    #[cfg(has_ui_probe)]
    let probe_cmds: Arc<std::sync::Mutex<std::collections::VecDeque<String>>> =
        Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    #[cfg(has_ui_probe)]
    let probe_cmds_bg = Arc::clone(&probe_cmds);
    #[cfg(has_ui_probe)]
    let no_watchdog = std::env::var_os("HEXA_DROP_PANEL_NO_WATCHDOG").is_some();

    // Exit immediately when parent closes stdin or sends QUIT.
    let _ = std::thread::Builder::new()
        .name("drop-panel-stdin".into())
        .spawn(move || {
            let mut line = String::new();
            let stdin = std::io::stdin();
            loop {
                line.clear();
                match stdin.read_line(&mut line) {
                    Ok(0) | Err(_) => std::process::exit(0),
                    Ok(_) if line.trim() == "QUIT" => std::process::exit(0),
                    Ok(_) => {
                        #[cfg(has_ui_probe)]
                        {
                            let trimmed = line.trim();
                            if !trimmed.is_empty()
                                && let Ok(mut q) = probe_cmds_bg.lock()
                            {
                                q.push_back(trimmed.to_owned());
                            }
                        }
                    }
                }
            }
        });

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let rect = NSRect::new(
        NSPoint::new(x, y),
        NSSize::new(DROP_PANEL_WIDTH, DROP_PANEL_HEIGHT),
    );
    let local_rect = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(DROP_PANEL_WIDTH, DROP_PANEL_HEIGHT),
    );
    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        mtm.alloc::<NSPanel>(),
        rect,
        style,
        NSBackingStoreType::Buffered,
        false,
    );
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(true);
    panel.setLevel(NS_POPUP_MENU_WINDOW_LEVEL);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Transient
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    // SAFETY: Owned by `Retained<NSPanel>`.
    unsafe {
        panel.setReleasedWhenClosed(false);
    }

    // Position panel first so `backingScaleFactor()` reflects the target screen accurately.
    panel.setFrame_display(rect, false);
    let scale = panel.backingScaleFactor();
    let count = count.max(1);
    let state = Rc::new(RefCell::new(HelperPanelState {
        hovered: false,
        dropped: false,
        count,
        exit_gen: 0,
        panel: None,
        surface: DropSurfacePool::new(scale),
    }));

    let alloc = mtm
        .alloc::<HexaTrayDropPanelView>()
        .set_ivars(HelperPanelIvars {
            state: Rc::clone(&state),
        });
    // SAFETY: Standard `initWithFrame:` on main thread.
    let drop_view: Retained<HexaTrayDropPanelView> =
        unsafe { msg_send![super(alloc), initWithFrame: local_rect] };
    drop_view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    // SAFETY: `NSPasteboardTypeFileURL` is a static AppKit pasteboard type constant.
    unsafe {
        let types = NSArray::from_slice(&[NSPasteboardTypeFileURL]);
        drop_view.registerForDraggedTypes(&types);
    }
    panel.setContentView(Some(&drop_view));
    {
        let mut st = state.borrow_mut();
        st.surface.attach_layer(&drop_view, local_rect, scale);
        st.surface.present(false, count);
    }
    panel.orderFrontRegardless();
    state.borrow_mut().panel = Some(panel);

    // Failsafe watchdog: exit cleanly as soon as the mouse drag ends anywhere on screen.
    let watchdog_state = Rc::clone(&state);
    let watchdog = RcBlock::new(move |_timer: NonNull<NSTimer>| {
        #[cfg(has_ui_probe)]
        {
            while let Some(cmd) = probe_cmds.lock().ok().and_then(|mut q| q.pop_front()) {
                if cmd == "HOVER 1" || cmd == "HOVER 0" {
                    let hovered = cmd == "HOVER 1";
                    {
                        let mut st = watchdog_state.borrow_mut();
                        st.hovered = hovered;
                        let count = st.count;
                        st.surface.present(hovered, count);
                    }
                    helper_emit(if hovered { "ENTER" } else { "EXIT" });
                } else if cmd.starts_with("DROP ") {
                    {
                        let mut st = watchdog_state.borrow_mut();
                        st.hovered = false;
                        st.dropped = true;
                        if let Some(panel) = &st.panel {
                            panel.orderOut(None);
                        }
                    }
                    helper_emit(&cmd);
                    schedule_helper_exit_soon(0.04);
                }
            }
            if no_watchdog {
                return;
            }
        }
        if !watchdog_state.borrow().dropped && NSEvent::pressedMouseButtons() == 0 {
            std::process::exit(0);
        }
    });
    #[cfg(has_ui_probe)]
    let watchdog_interval = if no_watchdog {
        0.04
    } else {
        HELPER_WATCHDOG_SECS
    };
    #[cfg(not(has_ui_probe))]
    let watchdog_interval = HELPER_WATCHDOG_SECS;
    // SAFETY: Repeating main-runloop watchdog for the ephemeral helper process.
    let _watchdog_timer = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_repeats_block(watchdog_interval, true, &watchdog)
    };

    app.run();
    ExitCode::SUCCESS
}

fn helper_emit(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn schedule_helper_exit_if_unhovered(state_rc: Rc<RefCell<HelperPanelState>>, expected_gen: u64) {
    let block = RcBlock::new(move |_timer: NonNull<NSTimer>| {
        let st = state_rc.borrow();
        if st.exit_gen == expected_gen && !st.hovered && !st.dropped {
            std::process::exit(0);
        }
    });
    // SAFETY: One-shot timer on helper's main run loop.
    unsafe {
        let _ = NSTimer::scheduledTimerWithTimeInterval_repeats_block(
            HELPER_EXIT_GRACE_SECS,
            false,
            &block,
        );
    }
}

fn schedule_helper_exit_soon(delay_secs: f64) {
    let block = RcBlock::new(move |_timer: NonNull<NSTimer>| {
        std::process::exit(0);
    });
    // SAFETY: One-shot timer on helper's main run loop.
    unsafe {
        let _ = NSTimer::scheduledTimerWithTimeInterval_repeats_block(delay_secs, false, &block);
    }
}

fn paint_drop_panel_software(c: &mut Canvas, dark: bool, accent: u32, hovered: bool, count: usize) {
    paint_tray_drop_panel(
        c,
        [DROP_PANEL_WIDTH as u32, DROP_PANEL_HEIGHT as u32],
        DROP_PANEL_CORNER_RADIUS as u32,
        dark,
        accent,
        hovered,
        count,
    );
}

// ---------------------------------------------------------------------------
// Keep-open NSMenuItem custom view (e.g. "Refresh Devices" without closing tray)
// ---------------------------------------------------------------------------

const MENU_ROW_HEIGHT: f64 = 22.0;
const MENU_ROW_TEXT_X: f64 = 14.0;
const MENU_ROW_MIN_WIDTH: f64 = 160.0;

struct KeepOpenIvars {
    title: RefCell<String>,
    enabled: Cell<bool>,
    hovered: Cell<bool>,
    tracking: RefCell<Option<Retained<NSTrackingArea>>>,
    on_click: Rc<dyn Fn()>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = KeepOpenIvars]
    struct HexaKeepOpenMenuItemView;

    unsafe impl NSObjectProtocol for HexaKeepOpenMenuItemView {}

    impl HexaKeepOpenMenuItemView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            // SAFETY: Standard `[super updateTrackingAreas]` on main thread.
            unsafe {
                let _: () = msg_send![super(self), updateTrackingAreas];
            }
            if let Some(old) = self.ivars().tracking.borrow_mut().take() {
                self.removeTrackingArea(&old);
            }
            let opts = NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::ActiveAlways
                | NSTrackingAreaOptions::InVisibleRect;
            // SAFETY: `self` is the owner of this tracking area and removes it on update/drop.
            let area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    self.mtm().alloc::<NSTrackingArea>(),
                    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0)),
                    opts,
                    Some(self),
                    None,
                )
            };
            self.addTrackingArea(&area);
            *self.ivars().tracking.borrow_mut() = Some(area);
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, _event: &NSEvent) {
            self.ivars().hovered.set(true);
            self.setNeedsDisplay(true);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.ivars().hovered.set(false);
            self.setNeedsDisplay(true);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            // Swallow mouseDown so `NSMenu` stays open while waiting for mouseUp.
            self.setNeedsDisplay(true);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let loc = self.convertPoint_fromView(event.locationInWindow(), None);
            if self.ivars().enabled.get() && NSPointInRect(loc, self.bounds()) {
                (self.ivars().on_click)();
            }
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let bounds = self.bounds();
            let enabled = self.ivars().enabled.get();
            let hovered = enabled && self.ivars().hovered.get();
            if hovered {
                let pill = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                    NSRect::new(
                        NSPoint::new(bounds.origin.x + 5.0, bounds.origin.y),
                        NSSize::new((bounds.size.width - 10.0).max(0.0), bounds.size.height),
                    ),
                    4.0,
                    4.0,
                );
                NSColor::selectedContentBackgroundColor().setFill();
                pill.fill();
            }
            let title = self.ivars().title.borrow();
            let color = if hovered {
                NSColor::whiteColor()
            } else if enabled {
                NSColor::labelColor()
            } else {
                NSColor::tertiaryLabelColor()
            };
            draw_menu_row_text(&title, bounds, color);
        }
    }
);

pub(super) struct KeepOpenHandle {
    view: Retained<HexaKeepOpenMenuItemView>,
}

impl KeepOpenHandle {
    pub(super) fn update(&self, label: &str, enabled: bool) {
        *self.view.ivars().title.borrow_mut() = label.to_owned();
        self.view.ivars().enabled.set(enabled);
        if !enabled {
            self.view.ivars().hovered.set(false);
        }
        self.view.setNeedsDisplay(true);
    }
}

/// Attach a click-handling `NSView` to `ns_menu[index]` so clicking it runs `on_click`
/// without dismissing the open tray menu or submenu.
pub(super) fn attach_keep_open_view(
    ns_menu: *mut AnyObject,
    index: usize,
    label: &str,
    enabled: bool,
    on_click: impl Fn() + 'static,
) -> Option<KeepOpenHandle> {
    if ns_menu.is_null() {
        return None;
    }
    let mtm = MainThreadMarker::new()?;
    // SAFETY: Main thread; bounds checked against `numberOfItems` before `itemAtIndex:`.
    unsafe {
        let count: isize = msg_send![ns_menu, numberOfItems];
        if (index as isize) >= count {
            return None;
        }
        let item: *mut AnyObject = msg_send![ns_menu, itemAtIndex: index as isize];
        if item.is_null() {
            return None;
        }
        let width =
            (measure_menu_text_width(label) + MENU_ROW_TEXT_X * 2.0).max(MENU_ROW_MIN_WIDTH);
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, MENU_ROW_HEIGHT));
        let alloc = mtm
            .alloc::<HexaKeepOpenMenuItemView>()
            .set_ivars(KeepOpenIvars {
                title: RefCell::new(label.to_owned()),
                enabled: Cell::new(enabled),
                hovered: Cell::new(false),
                tracking: RefCell::new(None),
                on_click: Rc::new(on_click),
            });
        let view: Retained<HexaKeepOpenMenuItemView> =
            msg_send![super(alloc), initWithFrame: frame];
        view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        let _: () = msg_send![item, setView: &*view];
        Some(KeepOpenHandle { view })
    }
}

fn measure_menu_text_width(text: &str) -> f64 {
    objc2::rc::autoreleasepool(|_| {
        let font_key = NSString::from_str("NSFont");
        // SAFETY: Standard AppKit menu font measurement on main thread.
        unsafe {
            let Some(font): Option<Retained<AnyObject>> =
                msg_send![class!(NSFont), menuFontOfSize: 0.0f64]
            else {
                return 0.0;
            };
            let attrs = NSDictionary::<NSString, AnyObject>::from_slices(&[&*font_key], &[&*font]);
            let ns_text = NSString::from_str(text);
            let sz: CGSize = msg_send![&*ns_text, sizeWithAttributes: &*attrs];
            sz.width
        }
    })
}

fn draw_menu_row_text(text: &str, bounds: NSRect, color: Retained<NSColor>) {
    objc2::rc::autoreleasepool(|_| {
        let font_key = NSString::from_str("NSFont");
        let color_key = NSString::from_str("NSColor");
        // SAFETY: Standard AppKit `NSAttributedString` drawing on main thread.
        unsafe {
            let Some(font): Option<Retained<AnyObject>> =
                msg_send![class!(NSFont), menuFontOfSize: 0.0f64]
            else {
                return;
            };
            let color_obj = Retained::cast_unchecked::<AnyObject>(color);
            let attrs = NSDictionary::<NSString, AnyObject>::from_slices(
                &[&*font_key, &*color_key],
                &[&*font, &*color_obj],
            );
            let ns_text = NSString::from_str(text);
            let sz: CGSize = msg_send![&*ns_text, sizeWithAttributes: &*attrs];
            let y = ((bounds.size.height - sz.height) * 0.5).floor();
            let rect = NSRect::new(
                NSPoint::new(MENU_ROW_TEXT_X, y),
                NSSize::new(
                    (bounds.size.width - MENU_ROW_TEXT_X * 2.0).max(0.0),
                    sz.height,
                ),
            );
            let attr_alloc: Allocated<AnyObject> = msg_send![class!(NSAttributedString), alloc];
            let attr_str: Retained<AnyObject> =
                msg_send![attr_alloc, initWithString: &*ns_text, attributes: &*attrs];
            let _: () = msg_send![&*attr_str, drawInRect: rect];
        }
    });
}
