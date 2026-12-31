use std::{
    collections::BTreeMap, ffi::OsString, mem::size_of, os::windows::ffi::OsStringExt, path::Path,
    thread, time::Duration,
};

use anyhow::{Context, anyhow};
use windows::{
    Win32::{
        Foundation::{BOOL, CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, HWND, LPARAM, RECT},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
            Gdi::{
                DISPLAY_DEVICEW, EnumDisplayDevicesW, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST,
                MONITORINFOEXW, MonitorFromWindow,
            },
        },
        System::Threading::{
            GetCurrentProcessId, OpenProcess, PROCESS_NAME_FORMAT,
            PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        },
        UI::WindowsAndMessaging::{
            EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindow,
            GetWindowLongPtrW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
            SW_RESTORE, SetForegroundWindow, ShowWindowAsync, WS_EX_TOOLWINDOW,
        },
    },
    core::PCWSTR,
};

use super::Target;

#[derive(Clone)]
struct Window {
    hwnd: HWND,
    app: String,
    name: String,
    title: String,
    minimized: bool,
}

pub(super) struct PreviousFocus {
    hwnd: isize,
    app: String,
}

pub(super) fn capture() -> Option<PreviousFocus> {
    // SAFETY: GetForegroundWindow has no preconditions.
    let foreground = unsafe { GetForegroundWindow() };
    windows()
        .ok()?
        .into_iter()
        .find(|window| window.hwnd == foreground)
        .map(|window| PreviousFocus {
            hwnd: window.hwnd.0 as isize,
            app: window.app,
        })
}

pub(super) fn targets() -> anyhow::Result<Vec<Target>> {
    let windows = windows()?;
    let mut apps = BTreeMap::<String, String>::new();
    let mut targets = Vec::new();
    for window in windows {
        apps.entry(window.app.clone())
            .or_insert(window.name.clone());
        targets.push(Target::Window {
            app: window.app,
            name: window.name,
            title: window.title,
        });
    }
    targets.extend(
        apps.into_iter()
            .map(|(app, name)| Target::App { app, name }),
    );
    targets.extend(
        displays()?
            .into_iter()
            .map(|(id, name, _)| Target::Display { id, name }),
    );
    Ok(targets)
}

pub(super) fn activate(target: &Target) -> anyhow::Result<()> {
    let hwnd = match target {
        Target::App { app, .. } => windows()?
            .into_iter()
            .find(|window| window.app == *app)
            .map(|window| window.hwnd)
            .ok_or_else(|| anyhow!("The application has no available window"))?,
        Target::Window { app, title, .. } => {
            let matching = windows()?
                .into_iter()
                .filter(|window| window.app == *app && window.title == *title)
                .collect::<Vec<_>>();
            match matching.as_slice() {
                [window] => window.hwnd,
                [] => return Err(anyhow!("The selected window is no longer available")),
                _ => {
                    return Err(anyhow!(
                        "More than one window has this title in the selected application"
                    ));
                }
            }
        }
        Target::Display { id, .. } => {
            let matching = displays()?
                .into_iter()
                .filter(|(candidate, _, _)| candidate == id)
                .collect::<Vec<_>>();
            let monitor = match matching.as_slice() {
                [(_, _, monitor)] => *monitor,
                [] => return Err(anyhow!("The selected display is no longer available")),
                _ => return Err(anyhow!("The selected display identifier is ambiguous")),
            };
            windows()?
                .into_iter()
                .find(|window| {
                    // SAFETY: `window.hwnd` is a window handle enumerated on this desktop.
                    let on_monitor = unsafe {
                        MonitorFromWindow(window.hwnd, MONITOR_DEFAULTTONEAREST) == monitor
                    };
                    !window.minimized && on_monitor
                })
                .map(|window| window.hwnd)
                .ok_or_else(|| {
                    anyhow!("No visible application window is available on this display")
                })?
        }
    };

    focus_hwnd(hwnd)
}

pub(super) fn restore(previous: &PreviousFocus) -> anyhow::Result<()> {
    let windows = windows()?;
    let hwnd = windows
        .iter()
        .find(|window| window.hwnd.0 as isize == previous.hwnd)
        .or_else(|| windows.iter().find(|window| window.app == previous.app))
        .map(|window| window.hwnd)
        .ok_or_else(|| anyhow!("The previous window is no longer available"))?;
    focus_hwnd(hwnd)
}

fn focus_hwnd(hwnd: HWND) -> anyhow::Result<()> {
    // SAFETY: `hwnd` is a valid top-level window handle; these Win32 calls accept any HWND.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
    for _ in 0..5 {
        // SAFETY: GetForegroundWindow has no preconditions.
        if unsafe { GetForegroundWindow() } == hwnd {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(40));
    }
    Err(anyhow!(
        "Windows denied the request to bring this window to the foreground"
    ))
}

fn windows() -> anyhow::Result<Vec<Window>> {
    let mut windows = Vec::new();
    // SAFETY: `windows` outlives the synchronous `EnumWindows` callback and is exclusively borrowed.
    unsafe {
        EnumWindows(
            Some(enum_window),
            LPARAM((&mut windows as *mut Vec<Window>) as isize),
        )
    }
    .context("Could not enumerate windows")?;
    Ok(windows)
}

unsafe extern "system" fn enum_window(hwnd: HWND, param: LPARAM) -> BOOL {
    // SAFETY: `param` carries the exclusive `&mut Vec<Window>` pointer passed to `EnumWindows`.
    let windows = unsafe { &mut *(param.0 as *mut Vec<Window>) };
    // SAFETY: `hwnd` is a live window handle supplied by `EnumWindows`.
    let skip = unsafe {
        !IsWindowVisible(hwnd).as_bool()
            || GetWindow(hwnd, GW_OWNER).is_ok()
            || (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0) != 0
    };
    if skip {
        return BOOL(1);
    }

    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a valid `u32` out-pointer matching `size_of::<u32>()`.
    let cloaked_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            size_of::<u32>() as u32,
        )
    }
    .is_ok();
    if cloaked_ok && cloaked != 0 {
        return BOOL(1);
    }

    let mut class = [0u16; 256];
    // SAFETY: `class` is a valid writable UTF-16 buffer for `GetClassNameW`.
    let class_len = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
    let class = String::from_utf16_lossy(&class[..class_len]);
    if matches!(
        class.as_str(),
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    ) {
        return BOOL(1);
    }

    let mut pid = 0;
    // SAFETY: `pid` is a valid out-pointer and `GetCurrentProcessId` has no preconditions.
    let current_pid = unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        GetCurrentProcessId()
    };
    if pid == 0 || pid == current_pid {
        return BOOL(1);
    }
    let Ok(path) = process_path(pid) else {
        return BOOL(1);
    };
    let basename = Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if is_shell_process(basename) {
        return BOOL(1);
    }

    let mut title = [0u16; 1024];
    // SAFETY: `title` is a valid writable UTF-16 buffer for `GetWindowTextW`.
    let len = unsafe { GetWindowTextW(hwnd, &mut title) } as usize;
    let title = String::from_utf16_lossy(&title[..len]).trim().to_string();
    if title.is_empty() {
        return BOOL(1);
    }
    // SAFETY: `hwnd` is a live window handle supplied by `EnumWindows`.
    let minimized = unsafe { IsIconic(hwnd) }.as_bool();
    windows.push(Window {
        hwnd,
        app: path.to_lowercase(),
        name: Path::new(&path)
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or(basename)
            .to_string(),
        title,
        minimized,
    });
    BOOL(1)
}

fn process_path(pid: u32) -> anyhow::Result<String> {
    // SAFETY: Opens a limited-information handle to `pid`; closed by `Handle::drop`.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        .with_context(|| format!("Could not inspect process {pid}"))?;
    let _handle = Handle(process);
    let mut path = vec![0u16; 260];
    loop {
        let mut len = path.len() as u32;
        // SAFETY: `process` is a valid handle and `path` has `len` writable UTF-16 code units.
        let result = unsafe {
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_FORMAT(0),
                windows::core::PWSTR(path.as_mut_ptr()),
                &mut len,
            )
        };
        match result {
            Ok(()) => {
                return Ok(OsString::from_wide(&path[..len as usize])
                    .to_string_lossy()
                    .into_owned());
            }
            Err(error)
                if error.code()
                    == windows::core::HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)
                    && path.len() < 32768 =>
            {
                path.resize((path.len() * 2).min(32768), 0);
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Could not read executable path for process {pid}"));
            }
        }
    }
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned process handle from `OpenProcess`.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn is_shell_process(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "shellexperiencehost.exe"
            | "startmenuexperiencehost.exe"
            | "searchhost.exe"
            | "searchapp.exe"
    )
}

fn displays() -> anyhow::Result<Vec<(String, String, windows::Win32::Graphics::Gdi::HMONITOR)>> {
    let mut monitors = Vec::new();
    // SAFETY: `monitors` outlives the synchronous `EnumDisplayMonitors` callback and is exclusively borrowed.
    unsafe {
        windows::Win32::Graphics::Gdi::EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor),
            LPARAM(
                (&mut monitors
                    as *mut Vec<(String, String, windows::Win32::Graphics::Gdi::HMONITOR)>)
                    as isize,
            ),
        )
    }
    .ok()
    .context("Could not enumerate displays")?;
    Ok(monitors)
}

unsafe extern "system" fn enum_monitor(
    monitor: windows::Win32::Graphics::Gdi::HMONITOR,
    _: windows::Win32::Graphics::Gdi::HDC,
    _: *mut RECT,
    param: LPARAM,
) -> BOOL {
    // SAFETY: `param` carries the exclusive `&mut Vec<_>` pointer passed to `EnumDisplayMonitors`.
    let monitors = unsafe {
        &mut *(param.0 as *mut Vec<(String, String, windows::Win32::Graphics::Gdi::HMONITOR)>)
    };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `info.monitorInfo.cbSize` is set to `size_of::<MONITORINFOEXW>()` for the extended struct.
    if !unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
        return BOOL(1);
    }
    let device_name = PCWSTR(info.szDevice.as_ptr());
    let mut adapter = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: `device_name` points into NUL-terminated `info.szDevice` and `adapter.cb` is initialized.
    if !unsafe {
        EnumDisplayDevicesW(
            device_name,
            0,
            &mut adapter,
            windows::Win32::UI::WindowsAndMessaging::EDD_GET_DEVICE_INTERFACE_NAME,
        )
    }
    .as_bool()
    {
        return BOOL(1);
    }
    let id = String::from_utf16_lossy(&adapter.DeviceID)
        .trim_end_matches('\0')
        .to_string();
    if id.is_empty() {
        return BOOL(1);
    }
    let name = String::from_utf16_lossy(&adapter.DeviceString)
        .trim_end_matches('\0')
        .to_string();
    monitors.push((id, name, monitor));
    BOOL(1)
}
