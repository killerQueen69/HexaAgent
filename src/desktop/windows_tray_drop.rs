//! Windows system-tray drag-and-drop target for LocalSend.
//!
//! Windows `Shell_NotifyIcon` icons live inside `explorer.exe`'s taskbar and do not expose an
//! `IDropTarget`. To keep idle CPU at 0.0% with zero global mouse hooks, a dedicated lightweight
//! STA thread installs an out-of-context `SetWinEventHook` on `EVENT_SYSTEM_CAPTURESTART`..
//! `EVENT_SYSTEM_DRAGDROPEND`. Only while a left-button drag is active does a 40 ms timer check
//! whether the cursor enters the tray icon rect (`Shell_NotifyIconGetRect`). Hovering the tray
//! icon spawns a borderless, rounded Win32 drop panel backed by `dialog_canvas::Canvas` +
//! `CreateDIBSection` and registered as a real OLE `IDropTarget` (`CF_HDROP`). Dropping files
//! destroys the panel immediately, releases its DIB and font cache, and forwards paths to the host.

use super::dialog_canvas::{
    Canvas, Palette, clear_system_fonts, paint_tray_drop_panel, windows_accent_color,
};
use std::{
    cell::RefCell,
    ffi::c_void,
    mem::size_of,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tao::window::Theme;
use windows::{
    Win32::{
        Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, POINTL, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute},
            Gdi::{
                BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CreateCompatibleDC,
                CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EndPaint,
                GetMonitorInfoW, HBITMAP, HGDIOBJ, InvalidateRect, MONITOR_DEFAULTTONEAREST,
                MONITORINFO, MonitorFromPoint, PAINTSTRUCT, SRCCOPY, SelectObject,
            },
        },
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL},
            LibraryLoader::GetModuleHandleW,
            Ole::{
                DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
                OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
            },
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
            SystemServices::MODIFIERKEYS_FLAGS,
            Threading::GetCurrentThreadId,
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON},
            Shell::{DragQueryFileW, HDROP, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect},
            WindowsAndMessaging::{
                CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
                DispatchMessageW, EVENT_SYSTEM_CAPTUREEND, EVENT_SYSTEM_CAPTURESTART,
                EVENT_SYSTEM_DRAGDROPEND, EVENT_SYSTEM_DRAGDROPSTART, GetCursorPos, GetMessageW,
                GetWindowRect, HWND_TOPMOST, KillTimer, MSG, PostThreadMessageW, RegisterClassW,
                SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SetTimer, SetWindowPos, ShowWindow,
                TranslateMessage, WINEVENT_OUTOFCONTEXT, WM_PAINT, WM_QUIT, WM_TIMER, WNDCLASSW,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::{GUID, PCWSTR, Result as WinResult, implement, w},
};

const DROP_PANEL_W: u32 = 264;
const DROP_PANEL_H: u32 = 160;
const DROP_PANEL_RADIUS: u32 = 12;
const SCREEN_MARGIN: i32 = 8;
const TRAY_HIT_PAD: i32 = 14;
const DRAG_MIN_MOVE_PX: i32 = 8;
const POLL_MS: u32 = 40;
const DISMISS_GRACE: Duration = Duration::from_millis(320);
const DROP_RELEASE_GRACE: Duration = Duration::from_millis(180);
const TIMER_POLL: usize = 1;
const CF_HDROP_FMT: u16 = 15;

const WATCHER_CLASS: PCWSTR = w!("HexaTrayDropWatcher");
const PANEL_CLASS: PCWSTR = w!("HexaTrayDropPanel");

pub(super) struct WinTrayDrop {
    tray_hwnd: isize,
    on_drop: Arc<dyn Fn(Vec<String>) + Send + Sync>,
    enabled: bool,
    worker_tid: Arc<AtomicU32>,
    worker: Option<JoinHandle<()>>,
}

impl WinTrayDrop {
    pub(super) fn new(
        tray_hwnd: isize,
        on_drop: impl Fn(Vec<String>) + Send + Sync + 'static,
    ) -> Self {
        Self {
            tray_hwnd,
            on_drop: Arc::new(on_drop),
            enabled: false,
            worker_tid: Arc::new(AtomicU32::new(0)),
            worker: None,
        }
    }

    pub(super) fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if enabled {
            self.start_worker();
        } else {
            self.stop_worker();
        }
    }

    fn start_worker(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let tray_hwnd = self.tray_hwnd;
        let on_drop = Arc::clone(&self.on_drop);
        let tid_slot = Arc::clone(&self.worker_tid);
        tid_slot.store(0, Ordering::Release);
        if let Ok(handle) = thread::Builder::new()
            .name("tray-drop-win".into())
            .stack_size(128 * 1024)
            .spawn(move || run_worker(tray_hwnd, on_drop, tid_slot))
        {
            self.worker = Some(handle);
        }
    }

    fn stop_worker(&mut self) {
        let tid = self.worker_tid.swap(0, Ordering::AcqRel);
        if tid != 0 {
            // SAFETY: Posts `WM_QUIT` to our own dedicated STA thread message loop.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WinTrayDrop {
    fn drop(&mut self) {
        self.enabled = false;
        self.stop_worker();
    }
}

struct PanelWindow {
    hwnd: HWND,
    phys_w: u32,
    phys_h: u32,
    dark: bool,
    accent: u32,
    hovered: bool,
    count: usize,
    canvas: Canvas,
    dib: HBITMAP,
    dib_bits: *mut u32,
}

impl PanelWindow {
    fn create(anchor: RECT, on_drop: Arc<dyn Fn(Vec<String>) + Send + Sync>) -> Option<Self> {
        let hinst = module_handle();
        // SAFETY: Creates a borderless non-activating topmost Win32 tool window on our STA thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                PANEL_CLASS,
                w!("LocalSend Drop"),
                WS_POPUP,
                0,
                0,
                DROP_PANEL_W as i32,
                DROP_PANEL_H as i32,
                None,
                None,
                hinst,
                None,
            )
            .ok()?
        };

        // Enable native Windows 11 rounded corners + shadow.
        let corner: i32 = DWMWCP_ROUND.0;
        // SAFETY: Valid HWND and `DWMWCP_ROUND` attribute value.
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                ptr::from_ref(&corner).cast(),
                size_of::<i32>() as u32,
            );
        }

        // Compute DPI-scaled frame positioned above (or below) the tray icon within work area.
        // SAFETY: `hwnd` is live on this thread.
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let phys_w = ((DROP_PANEL_W * dpi) + 48) / 96;
        let phys_h = ((DROP_PANEL_H * dpi) + 48) / 96;
        let (x, y) = compute_panel_pos(anchor, phys_w as i32, phys_h as i32);

        let dark = windows_is_dark_mode();
        let accent = windows_accent_color(dark);
        let mut canvas = Canvas::new(
            DROP_PANEL_W,
            DROP_PANEL_H,
            Palette::for_theme(if dark { Theme::Dark } else { Theme::Light }).background,
        );
        canvas.set_theme(if dark { Theme::Dark } else { Theme::Light });

        let (dib, dib_bits) = create_top_down_dib(phys_w, phys_h)?;

        let mut panel = Self {
            hwnd,
            phys_w,
            phys_h,
            dark,
            accent,
            hovered: false,
            count: 1,
            canvas,
            dib,
            dib_bits,
        };
        panel.repaint_dib();

        let drop_target: IDropTarget = WinDropTarget { hwnd, on_drop }.into();
        // SAFETY: `OleInitialize` succeeded on this STA thread and `hwnd` is owned here.
        if unsafe { RegisterDragDrop(hwnd, &drop_target) }.is_err() {
            panel.destroy();
            return None;
        }

        // SAFETY: Positions and shows the topmost drop panel without stealing focus.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                phys_w as i32,
                phys_h as i32,
                SWP_NOACTIVATE,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = InvalidateRect(hwnd, None, BOOL(0));
        }

        Some(panel)
    }

    fn repaint_dib(&mut self) {
        if self.dib_bits.is_null() {
            return;
        }
        let len = (self.phys_w as usize).saturating_mul(self.phys_h as usize);
        // SAFETY: `dib_bits` points to `len` valid 32-bit BGRA pixels owned by `self.dib`.
        let pixels = unsafe { std::slice::from_raw_parts_mut(self.dib_bits, len) };
        let dark = self.dark;
        let accent = self.accent;
        let hovered = self.hovered;
        let count = self.count;
        self.canvas
            .render_into(pixels, self.phys_w, self.phys_h, |c| {
                paint_tray_drop_panel(
                    c,
                    [DROP_PANEL_W, DROP_PANEL_H],
                    DROP_PANEL_RADIUS,
                    dark,
                    accent,
                    hovered,
                    count,
                );
            });
    }

    fn set_hover(&mut self, hovered: bool, count: Option<usize>) {
        let next_count = count.unwrap_or(self.count).max(1);
        if self.hovered == hovered && self.count == next_count {
            return;
        }
        self.hovered = hovered;
        self.count = next_count;
        self.repaint_dib();
        // SAFETY: `self.hwnd` is live on this STA thread.
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, BOOL(0));
        }
    }

    fn contains_point(&self, pt: POINT) -> bool {
        let mut r = RECT::default();
        // SAFETY: Reads screen rect of our own live window.
        if unsafe { GetWindowRect(self.hwnd, &mut r) }.is_ok() {
            pt.x >= r.left && pt.x <= r.right && pt.y >= r.top && pt.y <= r.bottom
        } else {
            false
        }
    }

    fn destroy(&mut self) {
        if !self.hwnd.0.is_null() {
            // SAFETY: Revokes OLE drop target and destroys our owned HWND on this STA thread.
            unsafe {
                let _ = RevokeDragDrop(self.hwnd);
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = HWND(ptr::null_mut());
        }
        if !self.dib.0.is_null() {
            // SAFETY: Deletes GDI bitmap created by `create_top_down_dib`.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.dib.0));
            }
            self.dib = HBITMAP(ptr::null_mut());
            self.dib_bits = ptr::null_mut();
        }
        clear_system_fonts();
    }
}

impl Drop for PanelWindow {
    fn drop(&mut self) {
        self.destroy();
    }
}

struct WorkerState {
    tray_hwnd: HWND,
    tray_uid: Option<u32>,
    watcher_hwnd: HWND,
    on_drop: Arc<dyn Fn(Vec<String>) + Send + Sync>,
    polling: bool,
    drag_start: POINT,
    drag_moved: bool,
    ole_hovered: bool,
    button_released_at: Option<Instant>,
    leave_since: Option<Instant>,
    panel: Option<PanelWindow>,
}

impl WorkerState {
    fn start_poll(&mut self) {
        if self.polling {
            return;
        }
        let mut pt = POINT::default();
        // SAFETY: Standard Win32 cursor query.
        let _ = unsafe { GetCursorPos(&mut pt) };
        self.drag_start = pt;
        self.drag_moved = false;
        self.button_released_at = None;
        self.leave_since = None;
        self.polling = true;
        // SAFETY: Starts a 40 ms timer on our watcher window while mouse button is held.
        unsafe {
            SetTimer(self.watcher_hwnd, TIMER_POLL, POLL_MS, None);
        }
    }

    fn stop_poll(&mut self) {
        if !self.polling {
            return;
        }
        self.polling = false;
        // SAFETY: Kills the drag poll timer so idle CPU returns to 0.0%.
        unsafe {
            let _ = KillTimer(self.watcher_hwnd, TIMER_POLL);
        }
    }

    fn close_panel(&mut self) {
        self.ole_hovered = false;
        self.leave_since = None;
        self.button_released_at = None;
        if let Some(mut panel) = self.panel.take() {
            panel.destroy();
        }
    }

    fn on_poll_tick(&mut self) {
        // SAFETY: Non-blocking left mouse button state check.
        let lbutton_down = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } < 0;
        let now = Instant::now();

        if !lbutton_down {
            if self.panel.is_some() {
                let since = *self.button_released_at.get_or_insert(now);
                // Give OLE `IDropTarget::Drop` a short window to fire before tearing down.
                let grace = if self.ole_hovered {
                    Duration::from_millis(600)
                } else {
                    DROP_RELEASE_GRACE
                };
                if now.duration_since(since) >= grace {
                    self.close_panel();
                    self.stop_poll();
                }
            } else {
                self.stop_poll();
            }
            return;
        }
        self.button_released_at = None;

        let mut pt = POINT::default();
        // SAFETY: Standard Win32 cursor query.
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return;
        }
        if !self.drag_moved {
            let dx = (pt.x - self.drag_start.x).abs();
            let dy = (pt.y - self.drag_start.y).abs();
            if dx < DRAG_MIN_MOVE_PX && dy < DRAG_MIN_MOVE_PX {
                return;
            }
            self.drag_moved = true;
        }

        let tray_rect = query_tray_rect(self.tray_hwnd, &mut self.tray_uid);
        let over_tray = tray_rect.is_some_and(|r| point_in_padded_rect(pt, r, TRAY_HIT_PAD));
        let over_panel = self.panel.as_ref().is_some_and(|p| p.contains_point(pt));

        if over_tray {
            self.leave_since = None;
            if self.panel.is_none()
                && let Some(rect) = tray_rect
            {
                self.panel = PanelWindow::create(rect, Arc::clone(&self.on_drop));
            }
        } else if over_panel || self.ole_hovered {
            self.leave_since = None;
        } else if self.panel.is_some() {
            let since = *self.leave_since.get_or_insert(now);
            if now.duration_since(since) >= DISMISS_GRACE {
                self.close_panel();
            }
        }
    }
}

thread_local! {
    static WORKER_STATE: RefCell<Option<WorkerState>> = const { RefCell::new(None) };
}

#[implement(IDropTarget)]
struct WinDropTarget {
    hwnd: HWND,
    on_drop: Arc<dyn Fn(Vec<String>) + Send + Sync>,
}

impl IDropTarget_Impl for WinDropTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: Option<&IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> WinResult<()> {
        let count = pdataobj.map_or(0, extract_hdrop_count);
        let effect = if count > 0 {
            WORKER_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.ole_hovered = true;
                    st.leave_since = None;
                    if let Some(panel) = st.panel.as_mut()
                        && panel.hwnd == self.hwnd
                    {
                        panel.set_hover(true, Some(count));
                    }
                }
            });
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
        if !pdweffect.is_null() {
            // SAFETY: OLE guarantees `pdweffect` is a valid out pointer.
            unsafe { *pdweffect = effect };
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> WinResult<()> {
        let hovered =
            WORKER_STATE.with(|cell| cell.borrow().as_ref().is_some_and(|s| s.ole_hovered));
        if !pdweffect.is_null() {
            // SAFETY: OLE guarantees `pdweffect` is a valid out pointer.
            unsafe {
                *pdweffect = if hovered {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
        }
        Ok(())
    }

    fn DragLeave(&self) -> WinResult<()> {
        WORKER_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.ole_hovered = false;
                st.leave_since = Some(Instant::now());
                if let Some(panel) = st.panel.as_mut()
                    && panel.hwnd == self.hwnd
                {
                    panel.set_hover(false, None);
                }
            }
        });
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: Option<&IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> WinResult<()> {
        let paths = pdataobj.map(extract_hdrop_paths).unwrap_or_default();
        WORKER_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.close_panel();
                st.stop_poll();
            }
        });
        let effect = if !paths.is_empty() {
            (self.on_drop)(paths);
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
        if !pdweffect.is_null() {
            // SAFETY: OLE guarantees `pdweffect` is a valid out pointer.
            unsafe { *pdweffect = effect };
        }
        Ok(())
    }
}

fn run_worker(
    tray_hwnd_raw: isize,
    on_drop: Arc<dyn Fn(Vec<String>) + Send + Sync>,
    tid_slot: Arc<AtomicU32>,
) {
    // SAFETY: Initializes OLE STA on this dedicated thread (required for `RegisterDragDrop`).
    if unsafe { OleInitialize(None) }.is_err() {
        return;
    }
    // SAFETY: Returns current Win32 thread ID.
    let tid = unsafe { GetCurrentThreadId() };
    tid_slot.store(tid, Ordering::Release);

    register_window_classes();
    let hinst = module_handle();
    // SAFETY: Hidden message-only/top-level watcher window owning the drag poll timer.
    let Ok(watcher_hwnd) = (unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            WATCHER_CLASS,
            w!("HexaTrayDropWatcher"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinst,
            None,
        )
    }) else {
        // SAFETY: Matches `OleInitialize`.
        unsafe { OleUninitialize() };
        return;
    };

    WORKER_STATE.with(|cell| {
        *cell.borrow_mut() = Some(WorkerState {
            tray_hwnd: HWND(tray_hwnd_raw as *mut c_void),
            tray_uid: None,
            watcher_hwnd,
            on_drop,
            polling: false,
            drag_start: POINT::default(),
            drag_moved: false,
            ole_hovered: false,
            button_released_at: None,
            leave_since: None,
            panel: None,
        });
    });

    // SAFETY: Out-of-context WinEvent hook (zero DLL injection, zero idle wakeups).
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_CAPTURESTART,
            EVENT_SYSTEM_DRAGDROPEND,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };

    let mut msg = MSG::default();
    // SAFETY: Standard Win32 STA message loop; exits on `WM_QUIT`.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if !hook.0.is_null() {
        // SAFETY: Unhooks the hook registered above on this thread.
        unsafe {
            let _ = UnhookWinEvent(hook);
        }
    }
    WORKER_STATE.with(|cell| {
        if let Some(mut st) = cell.borrow_mut().take() {
            st.close_panel();
            st.stop_poll();
        }
    });
    // SAFETY: Destroys watcher window owned by this thread and uninitializes OLE.
    unsafe {
        let _ = DestroyWindow(watcher_hwnd);
        OleUninitialize();
    }
    clear_system_fonts();
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    if matches!(
        event,
        EVENT_SYSTEM_CAPTURESTART | EVENT_SYSTEM_DRAGDROPSTART
    ) {
        // SAFETY: Fast non-blocking left-button check before starting drag poll timer.
        if unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } < 0 {
            WORKER_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.start_poll();
                }
            });
        }
    } else if matches!(event, EVENT_SYSTEM_CAPTUREEND | EVENT_SYSTEM_DRAGDROPEND) {
        WORKER_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut()
                && st.panel.is_some()
                && st.button_released_at.is_none()
            {
                st.button_released_at = Some(Instant::now());
            }
        });
    }
}

unsafe extern "system" fn watcher_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_TIMER && wparam.0 == TIMER_POLL {
        WORKER_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.on_poll_tick();
            }
        });
        return LRESULT(0);
    }
    // SAFETY: Standard Win32 default window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn panel_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_PAINT {
        let mut ps = PAINTSTRUCT::default();
        // SAFETY: Standard `BeginPaint` / `BitBlt` / `EndPaint` for our DIB-backed panel.
        unsafe {
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.0.is_null() {
                WORKER_STATE.with(|cell| {
                    if let Some(st) = cell.borrow().as_ref()
                        && let Some(panel) = st.panel.as_ref()
                        && panel.hwnd == hwnd
                        && !panel.dib.0.is_null()
                    {
                        let mem_dc = CreateCompatibleDC(hdc);
                        if !mem_dc.0.is_null() {
                            let old = SelectObject(mem_dc, HGDIOBJ(panel.dib.0));
                            let _ = BitBlt(
                                hdc,
                                0,
                                0,
                                panel.phys_w as i32,
                                panel.phys_h as i32,
                                mem_dc,
                                0,
                                0,
                                SRCCOPY,
                            );
                            SelectObject(mem_dc, old);
                            let _ = DeleteDC(mem_dc);
                        }
                    }
                });
            }
            let _ = EndPaint(hwnd, &ps);
        }
        return LRESULT(0);
    }
    // SAFETY: Standard Win32 default window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn register_window_classes() {
    let hinst = module_handle();
    let watcher_cls = WNDCLASSW {
        lpfnWndProc: Some(watcher_wnd_proc),
        hInstance: hinst.into(),
        lpszClassName: WATCHER_CLASS,
        ..Default::default()
    };
    let panel_cls = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(panel_wnd_proc),
        hInstance: hinst.into(),
        lpszClassName: PANEL_CLASS,
        ..Default::default()
    };
    // SAFETY: Registers per-process window classes; duplicate registrations are harmlessly ignored.
    unsafe {
        RegisterClassW(&watcher_cls);
        RegisterClassW(&panel_cls);
    }
}

fn module_handle() -> windows::Win32::Foundation::HMODULE {
    // SAFETY: Passing `None` returns the current executable's HMODULE.
    unsafe { GetModuleHandleW(None).unwrap_or_default() }
}

fn query_tray_rect(hwnd: HWND, cached_uid: &mut Option<u32>) -> Option<RECT> {
    if hwnd.0.is_null() {
        return None;
    }
    let try_uid = |uid: u32| -> Option<RECT> {
        let id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: hwnd,
            uID: uid,
            guidItem: GUID::zeroed(),
        };
        // SAFETY: `id` has valid `cbSize` and live tray-icon `HWND`.
        unsafe { Shell_NotifyIconGetRect(&id) }.ok()
    };
    if let Some(uid) = *cached_uid
        && let Some(rect) = try_uid(uid)
    {
        return Some(rect);
    }
    for uid in 1..=8u32 {
        if let Some(rect) = try_uid(uid) {
            *cached_uid = Some(uid);
            return Some(rect);
        }
    }
    None
}

fn point_in_padded_rect(pt: POINT, r: RECT, pad: i32) -> bool {
    pt.x >= r.left - pad && pt.x <= r.right + pad && pt.y >= r.top - pad && pt.y <= r.bottom + pad
}

fn compute_panel_pos(anchor: RECT, width: i32, height: i32) -> (i32, i32) {
    let center = POINT {
        x: (anchor.left + anchor.right) / 2,
        y: (anchor.top + anchor.bottom) / 2,
    };
    let mut work = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    // SAFETY: Standard monitor work-area query for `center`.
    unsafe {
        let mon = MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST);
        if !mon.0.is_null() {
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(mon, &mut info).as_bool() {
                work = info.rcWork;
            }
        }
    }
    let min_x = work.left + SCREEN_MARGIN;
    let max_x = (work.right - width - SCREEN_MARGIN).max(min_x);
    let x = (center.x - width / 2).clamp(min_x, max_x);
    // Prefer directly above the tray icon; flip below if taskbar is docked at the top.
    let above_y = anchor.top - height - SCREEN_MARGIN;
    let y = if above_y >= work.top + SCREEN_MARGIN {
        above_y
    } else {
        (anchor.bottom + SCREEN_MARGIN).min(work.bottom - height - SCREEN_MARGIN)
    };
    (x, y)
}

fn create_top_down_dib(width: u32, height: u32) -> Option<(HBITMAP, *mut u32)> {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32), // top-down DIB matching Canvas row order
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = ptr::null_mut();
    // SAFETY: Creates a 32-bit BGRA DIB section owned by the caller.
    let hbm = unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
    if hbm.0.is_null() || bits.is_null() {
        return None;
    }
    Some((hbm, bits.cast::<u32>()))
}

fn windows_is_dark_mode() -> bool {
    let mut value = 1u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: Reads standard 4-byte `AppsUseLightTheme` DWORD from HKCU.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    status.is_ok() && value == 0
}

fn hdrop_format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP_FMT,
        ptd: ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn extract_hdrop_count(data_obj: &IDataObject) -> usize {
    let fmt = hdrop_format();
    // SAFETY: Queries `CF_HDROP` HGLOBAL from OLE `IDataObject` and releases `STGMEDIUM`.
    let Ok(mut medium) = (unsafe { data_obj.GetData(&fmt) }) else {
        return 0;
    };
    let mut count = 0usize;
    // SAFETY: `CF_HDROP` `HGLOBAL` handle is directly an `HDROP` for `DragQueryFileW`; always release.
    unsafe {
        if medium.tymed == TYMED_HGLOBAL.0 as u32 {
            let hglobal = medium.u.hGlobal;
            if !hglobal.0.is_null() {
                count = DragQueryFileW(HDROP(hglobal.0), u32::MAX, None) as usize;
            }
        }
        ReleaseStgMedium(&mut medium);
    }
    count
}

fn extract_hdrop_paths(data_obj: &IDataObject) -> Vec<String> {
    let fmt = hdrop_format();
    // SAFETY: Queries `CF_HDROP` HGLOBAL from OLE `IDataObject` and releases `STGMEDIUM`.
    let Ok(mut medium) = (unsafe { data_obj.GetData(&fmt) }) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    // SAFETY: `CF_HDROP` `HGLOBAL` handle is directly an `HDROP` for `DragQueryFileW`; always release.
    unsafe {
        if medium.tymed == TYMED_HGLOBAL.0 as u32 {
            let hglobal = medium.u.hGlobal;
            if !hglobal.0.is_null() {
                let hdrop = HDROP(hglobal.0);
                let count = DragQueryFileW(hdrop, u32::MAX, None);
                paths.reserve(count as usize);
                for i in 0..count {
                    let len = DragQueryFileW(hdrop, i, None);
                    if len == 0 {
                        continue;
                    }
                    let mut buf = vec![0u16; (len as usize) + 1];
                    let written = DragQueryFileW(hdrop, i, Some(&mut buf));
                    if written > 0 {
                        let s = String::from_utf16_lossy(&buf[..written as usize]);
                        if !s.is_empty() {
                            paths.push(s);
                        }
                    }
                }
            }
        }
        ReleaseStgMedium(&mut medium);
    }
    paths
}
