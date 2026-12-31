//! macOS WidgetKit / Control Center integration via short-lived self-spawned reload child
//! (`hexa-agent --reload-widgets <mode>`) and PlugInKit.
//!
//! Spawning `hexa-agent` itself satisfies `chronod`'s `BaseBoard` executable-to-bundle match
//! while keeping WidgetKit/SwiftUI frameworks completely out of the long-running daemon's RSS.

use std::{
    ffi::{CString, OsStr, c_char, c_int, c_void},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

pub const RELOAD_WIDGETS_ARG: &str = "--reload-widgets";
const EXTENSION_ID: &str = "com.hexatech.hexa-agent.widgets";
const RTLD_LAZY: c_int = 0x1;
const RTLD_LOCAL: c_int = 0x4;
const PROC_PIDPATHINFO_MAXSIZE: u32 = 4096;

static WIDGETS_ENABLED: AtomicBool = AtomicBool::new(false);
static RELOAD_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static RELOAD_PENDING: AtomicBool = AtomicBool::new(false);
static EXTENSION_LOCK: Mutex<()> = Mutex::new(());

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn proc_listallpids(buffer: *mut c_void, buffersize: c_int) -> c_int;
    fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
}

fn bridge_dylib_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let contents = exe.parent()?.parent()?;
    let candidate = contents.join("Frameworks/libHexaWidgetBridge.dylib");
    candidate.is_file().then_some(candidate)
}

fn appex_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let contents = exe.parent()?.parent()?;
    let candidate = contents.join("PlugIns/HexaAgentWidgets.appex");
    candidate.is_dir().then_some(candidate)
}

/// Entry point for the short-lived `hexa-agent --reload-widgets [all|controls|timelines]` child.
pub fn run_reload_helper(mode: &str) -> ExitCode {
    let reload_controls = matches!(mode, "all" | "controls");
    let reload_timelines = matches!(mode, "all" | "timelines");
    if !reload_controls && !reload_timelines {
        return ExitCode::SUCCESS;
    }
    let Some(dylib) = bridge_dylib_path() else {
        return ExitCode::SUCCESS;
    };
    let Ok(c_path) = CString::new(dylib.as_os_str().as_bytes()) else {
        return ExitCode::FAILURE;
    };
    // SAFETY: `c_path` is NUL-terminated and points to our signed sibling dylib inside the app bundle.
    let handle = unsafe { dlopen(c_path.as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
    if handle.is_null() {
        return ExitCode::FAILURE;
    }
    // SAFETY: `hexa_reload_widgets` is exported with `@_cdecl("hexa_reload_widgets")` and signature `extern "C" fn(bool, bool)`.
    let sym = unsafe { dlsym(handle, c"hexa_reload_widgets".as_ptr()) };
    if sym.is_null() {
        return ExitCode::FAILURE;
    }
    // SAFETY: `sym` has the exact ABI exported by `HostBridge.swift`.
    let reload_fn: unsafe extern "C" fn(bool, bool) = unsafe { std::mem::transmute(sym) };
    // SAFETY: Calls into `HostBridge.swift` which flushes XPC to `chronod` and exits cleanly.
    unsafe { reload_fn(reload_controls, reload_timelines) };
    ExitCode::SUCCESS
}

/// Terminate any running instance of our own `HexaAgentWidgets.appex` executable by exact path.
fn terminate_widget_extension(appex: &Path) {
    let target = appex.join("Contents/MacOS/HexaAgentWidgets");
    let target_bytes = target.as_os_str().as_bytes();
    // SAFETY: `proc_listallpids(null, 0)` returns the current PID count without writing memory.
    let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return;
    }
    let mut pids = vec![0i32; (count as usize).saturating_add(64)];
    let buf_bytes = (pids.len() * std::mem::size_of::<i32>()) as c_int;
    // SAFETY: `pids` is valid for `buf_bytes` bytes.
    let n = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), buf_bytes) };
    if n <= 0 {
        return;
    }
    let mut path_buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE as usize];
    let my_pid = std::process::id() as i32;
    for &pid in &pids[..(n as usize).min(pids.len())] {
        if pid <= 1 || pid == my_pid {
            continue;
        }
        // SAFETY: `path_buf` has capacity `PROC_PIDPATHINFO_MAXSIZE`.
        let len =
            unsafe { proc_pidpath(pid, path_buf.as_mut_ptr().cast(), PROC_PIDPATHINFO_MAXSIZE) };
        if len > 0 {
            let actual = OsStr::from_bytes(&path_buf[..len as usize]);
            if actual.as_bytes() == target_bytes {
                // SAFETY: Sends `SIGTERM` strictly to our own `HexaAgentWidgets` appex PID.
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
        }
    }
}

/// Registers or ignores `HexaAgentWidgets.appex` in macOS PlugInKit.
///
/// When disabling, we keep `-e ignore` intact (never calling `pluginkit -r`, which deletes the
/// ignore election and causes LaunchServices/`chronod` to re-register and respawn the extension)
/// and send `SIGTERM` strictly to our running `HexaAgentWidgets` process.
/// When enabling, we register + enable first and then trigger a Control Center / Widget reload so
/// controls appear immediately without needing to open Edit Control Center.
pub fn set_extension_enabled(enabled: bool) {
    WIDGETS_ENABLED.store(enabled, Ordering::Release);
    if !enabled {
        RELOAD_PENDING.store(false, Ordering::Release);
    }
    let Some(appex) = appex_path() else {
        return;
    };
    let _ = thread::Builder::new()
        .name("macos-widget-pluginkit".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let _guard = EXTENSION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            // Re-check latest state in case rapid toggling occurred while waiting for the lock.
            let desired = WIDGETS_ENABLED.load(Ordering::Acquire);
            if desired {
                let _ = Command::new("/usr/bin/pluginkit")
                    .arg("-a")
                    .arg(&appex)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = Command::new("/usr/bin/pluginkit")
                    .args(["-e", "use", "-i", EXTENSION_ID])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                drop(_guard);
                reload_widgets(true, true);
            } else {
                let _ = Command::new("/usr/bin/pluginkit")
                    .args(["-e", "ignore", "-i", EXTENSION_ID])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                terminate_widget_extension(&appex);
                drop(_guard);
                // Catch any late `chronod` wake from a rapid On -> Off toggle or bundle open.
                for delay in [2u64, 4u64] {
                    thread::sleep(std::time::Duration::from_secs(delay));
                    if WIDGETS_ENABLED.load(Ordering::Acquire) {
                        break;
                    }
                    let _guard = EXTENSION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                    if !WIDGETS_ENABLED.load(Ordering::Acquire) {
                        terminate_widget_extension(&appex);
                    }
                }
            }
        });
}

pub fn reload_widgets(controls: bool, timelines: bool) {
    if !WIDGETS_ENABLED.load(Ordering::Acquire) {
        RELOAD_PENDING.store(false, Ordering::Release);
        return;
    }
    if !controls && !timelines {
        return;
    }
    if bridge_dylib_path().is_none() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if RELOAD_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        RELOAD_PENDING.store(true, Ordering::Release);
        return;
    }
    let arg = match (controls, timelines) {
        (true, true) => "all",
        (true, false) => "controls",
        (false, true) => "timelines",
        (false, false) => unreachable!(),
    };
    let spawned = thread::Builder::new()
        .name("macos-widget-reload".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            loop {
                RELOAD_PENDING.store(false, Ordering::Release);
                if !WIDGETS_ENABLED.load(Ordering::Acquire) {
                    break;
                }
                let _guard = EXTENSION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                if !WIDGETS_ENABLED.load(Ordering::Acquire) {
                    break;
                }
                let _ = Command::new(&exe)
                    .args([RELOAD_WIDGETS_ARG, arg])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                drop(_guard);
                if !RELOAD_PENDING.swap(false, Ordering::AcqRel) {
                    break;
                }
            }
            RELOAD_IN_FLIGHT.store(false, Ordering::Release);
            if WIDGETS_ENABLED.load(Ordering::Acquire)
                && RELOAD_PENDING.swap(false, Ordering::AcqRel)
            {
                reload_widgets(true, true);
            }
        });
    if spawned.is_err() {
        RELOAD_IN_FLIGHT.store(false, Ordering::Release);
    }
}
