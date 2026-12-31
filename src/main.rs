#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod agent;
mod atomic_file;
// ponytail: mic read/write helpers remain in audio/* for shared cross-platform Input; core uses capture_clients() for MicrophoneUse.
#[allow(dead_code)]
mod audio;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod camera;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod desktop;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod home_assistant;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod instance;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod keychain;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod logging;
#[cfg(target_os = "macos")]
mod macos_key_access;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod mqtt_config;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod plugins;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod shortcut_config;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod uninstall;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod widgets;
#[cfg(windows)]
mod windows_com;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod worker_permit;

/// On macOS, `xzone_malloc` retains freed >=16 KB buffers in `Malloc Small` slabs and ignores
/// `malloc_zone_pressure_relief`. Routing page-sized+ allocations directly through `mmap`/`munmap`
/// returns burst buffers (dialog framebuffers, PNG decode/encode, JSON/HA payloads) to the kernel immediately.
#[cfg(target_os = "macos")]
#[cfg_attr(has_ui_probe, allow(dead_code))]
pub(crate) mod macos_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::ffi::c_void;

    #[cfg(target_arch = "aarch64")]
    const PAGE: usize = 16_384;
    #[cfg(not(target_arch = "aarch64"))]
    const PAGE: usize = 4_096;
    const THRESHOLD: usize = 16_384;

    const PROT_RW: i32 = 0x3;
    const MAP_PRIVATE_ANON: i32 = 0x1002;
    const MAP_FAILED: *mut c_void = !0usize as *mut c_void;

    unsafe extern "C" {
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            off: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    #[inline]
    const fn round_up(size: usize) -> Option<usize> {
        let mask = PAGE - 1;
        match size.checked_add(mask) {
            Some(v) => Some(v & !mask),
            None => None,
        }
    }

    #[inline]
    const fn use_mmap(layout: Layout) -> bool {
        layout.size() >= THRESHOLD && layout.align() <= PAGE
    }

    pub struct MmapThresholdAllocator;

    // SAFETY: Delegates sub-threshold layouts to `System` and page-aligned >=16 KB layouts to
    // anonymous `mmap`/`munmap`, preserving `GlobalAlloc` alignment, lifetime, and null-on-OOM rules.
    unsafe impl GlobalAlloc for MmapThresholdAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if use_mmap(layout) {
                let Some(len) = round_up(layout.size()) else {
                    return std::ptr::null_mut();
                };
                // SAFETY: `len` is a non-zero page multiple; anonymous mapping returns a page-aligned region or `MAP_FAILED`.
                let ptr =
                    unsafe { mmap(std::ptr::null_mut(), len, PROT_RW, MAP_PRIVATE_ANON, -1, 0) };
                if ptr == MAP_FAILED {
                    std::ptr::null_mut()
                } else {
                    ptr.cast::<u8>()
                }
            } else {
                // SAFETY: Caller upholds `GlobalAlloc::alloc` preconditions for `layout`.
                unsafe { System.alloc(layout) }
            }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            if use_mmap(layout) {
                // SAFETY: Anonymous `mmap` pages are guaranteed zero-initialized by the kernel.
                unsafe { self.alloc(layout) }
            } else {
                // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed` preconditions for `layout`.
                unsafe { System.alloc_zeroed(layout) }
            }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if use_mmap(layout) {
                if let Some(len) = round_up(layout.size()) {
                    // SAFETY: `ptr` was allocated by `self.alloc(layout)` with rounded length `len`.
                    unsafe {
                        munmap(ptr.cast::<c_void>(), len);
                    }
                }
            } else {
                // SAFETY: `ptr` was allocated by `System.alloc(layout)`.
                unsafe { System.dealloc(ptr, layout) }
            }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let old_mmap = use_mmap(layout);
            let Ok(new_layout) = Layout::from_size_align(new_size, layout.align()) else {
                return std::ptr::null_mut();
            };
            let new_mmap = use_mmap(new_layout);
            if old_mmap && new_mmap && round_up(layout.size()) == round_up(new_size) {
                return ptr;
            }
            if !old_mmap && !new_mmap {
                // SAFETY: Both old and new layouts belong to `System`; caller upholds `realloc` preconditions.
                return unsafe { System.realloc(ptr, layout, new_size) };
            }
            // SAFETY: `new_layout` is valid and non-zero (checked by caller / `from_size_align`).
            let next = unsafe { self.alloc(new_layout) };
            if !next.is_null() {
                // SAFETY: `ptr` and `next` are distinct valid allocations of at least `min(old, new)` bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(ptr, next, layout.size().min(new_size));
                    self.dealloc(ptr, layout);
                }
            }
            next
        }
    }

    #[cfg(not(has_ui_probe))]
    #[global_allocator]
    static ALLOC: MmapThresholdAllocator = MmapThresholdAllocator;
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    {
        // HexaAgent renders dialogs in software via softbuffer; disabling GTK3
        // GL probing avoids dlopen'ing Mesa/libLLVM (~50 MB RSS) on X11.
        if std::env::var_os("GDK_GL").is_none() {
            // SAFETY: called on the main thread at startup before spawning any threads.
            unsafe { std::env::set_var("GDK_GL", "disable") };
        }
        #[cfg(target_env = "gnu")]
        // SAFETY: `mallopt` is safe to call at startup before spawning threads.
        unsafe {
            libc::mallopt(libc::M_ARENA_MAX, 2);
        }
    }
    if std::env::args_os()
        .skip(1)
        .eq([std::ffi::OsStr::new("--version")])
        || std::env::args_os().skip(1).eq([std::ffi::OsStr::new("-V")])
    {
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    #[cfg(windows)]
    if std::env::args_os().skip(1).eq([agent::SENSOR_SERVICE_ARG]) {
        return agent::run_sensor_service();
    }
    #[cfg(target_os = "macos")]
    if std::env::args_os().skip(1).eq([macos_key_access::LOCK_ARG]) {
        return macos_key_access::lock_screen();
    }
    #[cfg(target_os = "macos")]
    if std::env::args_os()
        .skip(1)
        .eq([macos_key_access::CHECK_MEDIA_ARG])
    {
        return macos_key_access::check_media_permission();
    }
    #[cfg(target_os = "macos")]
    {
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() == Some(macos_key_access::MEDIA_KEY_ARG)
            && let Some(kind) = args.next()
            && args.next().is_none()
        {
            return macos_key_access::send_media_key(&kind);
        }
    }
    if std::env::args_os()
        .skip(1)
        .any(|arg| arg == instance::UPGRADE_STOP_ARG)
    {
        return desktop::run_upgrade_stop();
    }
    if std::env::args_os()
        .skip(1)
        .any(|arg| arg == uninstall::UNINSTALL_CLEANUP_ARG)
    {
        return desktop::run_uninstall_cleanup();
    }
    #[cfg(target_os = "macos")]
    {
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() == Some(desktop::TRAY_DROP_PANEL_ARG) {
            let x = args
                .next()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(200.0);
            let y = args
                .next()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(500.0);
            let count = args
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1);
            return desktop::run_tray_drop_panel(x, y, count);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() == Some(widgets::macos::RELOAD_WIDGETS_ARG) {
            let mode = args.next().unwrap_or_else(|| "all".into());
            return widgets::macos::run_reload_helper(&mode);
        }
    }
    if std::env::args().nth(1).as_deref() == Some(widgets::cli::WIDGET_CLI_ARG) {
        let args: Vec<String> = std::env::args().skip(2).collect();
        return widgets::cli::run(&args);
    }
    if let Err(error) = desktop::run() {
        eprintln!("{error:#}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn main() {
    eprintln!("HexaAgent supports Windows, macOS, and Linux.");
}
