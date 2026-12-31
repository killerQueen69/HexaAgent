//! Stable identifiers, lock state, and input idle time for the desktop session.

#[cfg(target_os = "linux")]
pub(crate) fn logind_session_id() -> Option<String> {
    let id = std::env::var("XDG_SESSION_ID").ok()?;
    (!id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)))
    .then_some(id)
}

#[cfg(target_os = "linux")]
pub(crate) fn session_id() -> Option<String> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let boot = boot.trim();
    let session = logind_session_id()?;
    (!boot.is_empty()).then(|| format!("linux:{boot}:{session}"))
}

#[cfg(target_os = "macos")]
pub(crate) fn session_id() -> Option<String> {
    use std::{
        ffi::{c_char, c_void},
        ptr,
    };

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SessionGetInfo(session: u32, session_id: *mut u32, attributes: *mut u32) -> i32;
    }
    unsafe extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            old: *mut c_void,
            length: *mut usize,
            new: *mut c_void,
            new_length: usize,
        ) -> i32;
    }

    const CALLER_SECURITY_SESSION: u32 = u32::MAX;
    const SESSION_HAS_GRAPHIC_ACCESS: u32 = 0x0010;
    let mut attributes = 0;
    let mut id = 0;
    // SAFETY: Both outputs point to writable UInt32s with the SDK's ABI.
    if unsafe { SessionGetInfo(CALLER_SECURITY_SESSION, &mut id, &mut attributes) } != 0
        || attributes & SESSION_HAS_GRAPHIC_ACCESS == 0
    {
        return None;
    }
    let mut boot = [0_u8; 64];
    let mut length = boot.len();
    // SAFETY: Read-only sysctl with the supplied, bounded writable buffer.
    if unsafe {
        sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            boot.as_mut_ptr().cast(),
            &mut length,
            ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    let uuid = std::ffi::CStr::from_bytes_until_nul(boot.get(..length)?)
        .ok()?
        .to_str()
        .ok()?;
    Some(format!("macos:{uuid}:{id}"))
}

#[cfg(windows)]
pub(crate) fn session_id() -> Option<String> {
    use ::windows::{
        Win32::System::RemoteDesktop::{
            WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOW,
            WTSQuerySessionInformationW, WTSSessionInfo,
        },
        core::PWSTR,
    };

    let mut buffer = PWSTR::null();
    let mut bytes = 0;
    // SAFETY: WTS allocates the buffer and returns its size through these outputs.
    unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfo,
            &mut buffer,
            &mut bytes,
        )
    }
    .ok()?;
    if buffer.is_null() {
        return None;
    }
    // SAFETY: A sufficiently large WTS session-info result contains WTSINFOW.
    // Read only the non-personal values and release the OS allocation.
    unsafe {
        let session = (bytes as usize >= std::mem::size_of::<WTSINFOW>())
            .then(|| {
                let session = &*buffer.0.cast::<WTSINFOW>();
                (session.SessionId != 0 && session.LogonTime > 0)
                    .then(|| format!("windows:{}:{}", session.SessionId, session.LogonTime))
            })
            .flatten();
        WTSFreeMemory(buffer.0.cast());
        session
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn is_locked() -> Option<bool> {
    use std::ffi::{c_char, c_void};

    type CfRef = *const c_void;
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> CfRef;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: CfRef);
        fn CFStringCreateWithCString(
            allocator: CfRef,
            value: *const c_char,
            encoding: u32,
        ) -> CfRef;
        fn CFDictionaryGetValue(dictionary: CfRef, key: CfRef) -> CfRef;
        fn CFGetTypeID(value: CfRef) -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(boolean: CfRef) -> u8;
    }

    // SAFETY: `CGSessionCopyCurrentDictionary` returns an owned CFDictionary or null.
    // The key string and dictionary are released before returning.
    unsafe {
        let dict = CGSessionCopyCurrentDictionary();
        if dict.is_null() {
            return None;
        }
        let key = CFStringCreateWithCString(
            std::ptr::null(),
            c"CGSSessionScreenIsLocked".as_ptr(),
            0x0800_0100, // kCFStringEncodingUTF8
        );
        let locked = if key.is_null() {
            None
        } else {
            let value = CFDictionaryGetValue(dict, key);
            CFRelease(key);
            if value.is_null() {
                // macOS omits CGSSessionScreenIsLocked while the screen is unlocked.
                Some(false)
            } else if CFGetTypeID(value) == CFBooleanGetTypeID() {
                Some(CFBooleanGetValue(value) != 0)
            } else {
                None
            }
        };
        CFRelease(dict);
        locked
    }
}

#[cfg(windows)]
pub(crate) fn is_locked() -> Option<bool> {
    use ::windows::{
        Win32::System::RemoteDesktop::{
            WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
            WTS_SESSIONSTATE_UNLOCK, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
            WTSSessionInfoEx,
        },
        core::PWSTR,
    };

    let mut buffer = PWSTR::null();
    let mut bytes = 0;
    // SAFETY: WTS allocates `buffer` and returns its byte length through these out-pointers.
    unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        )
    }
    .ok()?;
    if buffer.is_null() {
        return None;
    }
    // SAFETY: `bytes >= size_of::<WTSINFOEXW>()` guarantees a valid `WTSINFOEXW` header;
    // `Level == 1` activates the `WTSInfoExLevel1` union field. Memory is freed before return.
    unsafe {
        let locked = (bytes as usize >= std::mem::size_of::<WTSINFOEXW>())
            .then(|| {
                let info = &*buffer.0.cast::<WTSINFOEXW>();
                if info.Level == 1 {
                    match info.Data.WTSInfoExLevel1.SessionFlags as u32 {
                        WTS_SESSIONSTATE_LOCK => Some(true),
                        WTS_SESSIONSTATE_UNLOCK => Some(false),
                        _ => None,
                    }
                } else {
                    None
                }
            })
            .flatten();
        WTSFreeMemory(buffer.0.cast());
        locked
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn is_locked() -> Option<bool> {
    let session = logind_session_id().unwrap_or_else(|| "auto".into());
    let output = std::process::Command::new("timeout")
        .args([
            "--signal=KILL",
            "2s",
            "loginctl",
            "show-session",
            &session,
            "--property=LockedHint",
            "--value",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    match std::str::from_utf8(&output.stdout).ok()?.trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub(crate) fn is_locked() -> Option<bool> {
    None
}

#[cfg(target_os = "macos")]
pub(crate) fn idle_seconds() -> Option<u64> {
    const COMBINED_SESSION_STATE: i32 = 0;
    const ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
    }

    // SAFETY: Pure read-only CoreGraphics query taking scalar enum values.
    let seconds = unsafe {
        CGEventSourceSecondsSinceLastEventType(COMBINED_SESSION_STATE, ANY_INPUT_EVENT_TYPE)
    };
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds.floor() as u64)
}

#[cfg(windows)]
pub(crate) fn idle_seconds() -> Option<u64> {
    use ::windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetTickCount() -> u32;
    }

    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info.cbSize` matches `size_of::<LASTINPUTINFO>()`.
    if unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        // SAFETY: `GetTickCount` takes no arguments and returns monotonic uptime ms.
        let now = unsafe { GetTickCount() };
        Some(u64::from(now.wrapping_sub(info.dwTime)) / 1000)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn idle_seconds() -> Option<u64> {
    // ponytail: X11 uses x11rb screensaver directly; Wayland falls back to GNOME/Freedesktop D-Bus via gdbus.
    if std::env::var_os("WAYLAND_DISPLAY").is_none()
        && let Some(seconds) = x11_idle_seconds()
    {
        return Some(seconds);
    }
    gdbus_idle_ms(
        "org.gnome.Mutter.IdleMonitor",
        "/org/gnome/Mutter/IdleMonitor/Core",
        "org.gnome.Mutter.IdleMonitor.GetIdletime",
    )
    .or_else(|| {
        gdbus_idle_ms(
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver.GetSessionIdleTime",
        )
    })
    .map(|ms| ms / 1000)
}

#[cfg(target_os = "linux")]
fn x11_idle_seconds() -> Option<u64> {
    use x11rb::connection::Connection;

    let (conn, screen_num) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen_num)?.root;
    let reply = x11rb::protocol::screensaver::query_info(&conn, root)
        .ok()?
        .reply()
        .ok()?;
    Some(u64::from(reply.ms_since_user_input) / 1000)
}

#[cfg(target_os = "linux")]
fn gdbus_idle_ms(dest: &str, path: &str, method: &str) -> Option<u64> {
    let output = std::process::Command::new("timeout")
        .args([
            "--signal=KILL",
            "2s",
            "gdbus",
            "call",
            "--session",
            "--dest",
            dest,
            "--object-path",
            path,
            "--method",
            method,
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_gdbus_uint(std::str::from_utf8(&output.stdout).ok()?)
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub(crate) fn idle_seconds() -> Option<u64> {
    None
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_gdbus_uint(output: &str) -> Option<u64> {
    let inner = output.trim().strip_prefix('(')?.strip_suffix(')')?;
    let first = inner.split(',').next()?.trim();
    let digits = first.split_whitespace().last()?;
    digits.parse::<u64>().ok()
}

/// Stabilizes `last_active` timestamps against +/-2s quantization jitter while idle.
#[derive(Default)]
pub(crate) struct IdleTracker {
    last_active: Option<u64>,
    last_idle: Option<u64>,
}

impl IdleTracker {
    pub(crate) fn observe(&mut self, now_unix: u64, idle_secs: u64) -> (u64, u64, bool) {
        let candidate = now_unix.saturating_sub(idle_secs);
        let became_active = self
            .last_idle
            .is_some_and(|prev| prev >= 30 && idle_secs < 5);
        let stable_last_active = match self.last_active {
            Some(prev) if idle_secs >= 2 && candidate.abs_diff(prev) <= 2 => prev,
            _ => candidate,
        };
        self.last_active = Some(stable_last_active);
        self.last_idle = Some(idle_secs);
        (idle_secs, stable_last_active, became_active)
    }
}

/// Formats a Unix timestamp in seconds as UTC RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
// ponytail: Howard Hinnant civil-from-days avoids adding chrono/time for one timestamp string.
pub(crate) fn format_utc_rfc3339(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn validates_logind_session_id() {
        assert!(logind_session_id().is_none_or(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        }));
    }

    #[test]
    fn parses_gdbus_uint_replies() {
        assert_eq!(parse_gdbus_uint("(uint64 12500,)\n"), Some(12500));
        assert_eq!(parse_gdbus_uint("(uint32 0,)"), Some(0));
        assert_eq!(parse_gdbus_uint("(42,)"), Some(42));
        assert_eq!(parse_gdbus_uint("error"), None);
    }

    #[test]
    fn formats_utc_rfc3339_timestamps() {
        assert_eq!(format_utc_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_rfc3339(1_709_164_799), "2024-02-28T23:59:59Z");
        assert_eq!(format_utc_rfc3339(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(format_utc_rfc3339(1_735_689_600), "2025-01-01T00:00:00Z");
    }

    #[test]
    fn idle_tracker_stabilizes_last_active_and_detects_return() {
        let mut tracker = IdleTracker::default();
        let (idle, active, returned) = tracker.observe(1000, 10);
        assert_eq!((idle, active, returned), (10, 990, false));
        // 1s quantization jitter while remaining idle should not move last_active.
        let (idle, active, returned) = tracker.observe(1031, 40);
        assert_eq!((idle, active, returned), (40, 990, false));
        // New user input resets idle and triggers became_active.
        let (idle, active, returned) = tracker.observe(1040, 1);
        assert_eq!((idle, active, returned), (1, 1039, true));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_lock_and_idle_queries_do_not_fail_unexpectedly() {
        let _ = is_locked();
        assert!(idle_seconds().is_some());
    }

    #[cfg(windows)]
    #[test]
    fn windows_lock_and_idle_queries_do_not_fail_unexpectedly() {
        let _ = is_locked();
        assert!(idle_seconds().is_some());
    }
}
