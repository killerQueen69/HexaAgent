use objc2_core_graphics::{CGEvent, CGEventFlags, CGEventTapLocation, CGPreflightPostEventAccess};
use objc2_foundation::NSProcessInfo;
use std::{
    ffi::{c_char, c_int, c_void},
    process::ExitCode,
    sync::OnceLock,
};

pub(crate) const LOCK_ARG: &str = "--macos-lock-screen";
pub(crate) const CHECK_MEDIA_ARG: &str = "--macos-check-media-permission";
pub(crate) const MEDIA_KEY_ARG: &str = "--macos-media-key";
pub(crate) const PERMISSION_DENIED: u8 = 77;

pub(crate) const MR_PLAY: u32 = 0;
pub(crate) const MR_PAUSE: u32 = 1;
pub(crate) const MR_TOGGLE_PLAY_PAUSE: u32 = 2;
pub(crate) const MR_STOP: u32 = 3;
pub(crate) const MR_NEXT_TRACK: u32 = 4;
pub(crate) const MR_PREVIOUS_TRACK: u32 = 5;

type MediaRemoteSendCommandFn = unsafe extern "C" fn(u32, *const c_void) -> u8;

fn media_remote_send_fn() -> Option<MediaRemoteSendCommandFn> {
    static FN: OnceLock<Option<MediaRemoteSendCommandFn>> = OnceLock::new();
    *FN.get_or_init(|| {
        const RTLD_LAZY: c_int = 0x1;
        const RTLD_LOCAL: c_int = 0x4;
        unsafe extern "C" {
            fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
            fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        }
        // SAFETY: Loads macOS's system MediaRemote framework once for the process lifetime
        // and resolves `MRMediaRemoteSendCommand(MRCommand, CFDictionaryRef) -> Boolean`.
        unsafe {
            let handle = dlopen(
                c"/System/Library/PrivateFrameworks/MediaRemote.framework/MediaRemote".as_ptr(),
                RTLD_LAZY | RTLD_LOCAL,
            );
            if handle.is_null() {
                return None;
            }
            let sym = dlsym(handle, c"MRMediaRemoteSendCommand".as_ptr());
            (!sym.is_null())
                .then(|| std::mem::transmute::<*mut c_void, MediaRemoteSendCommandFn>(sym))
        }
    })
}

/// Sends a playback command directly to macOS's active Now Playing client (browsers, Spotify,
/// VLC, Music, etc.) without triggering `rcd`'s Apple Music fallback hijack.
pub(crate) fn send_media_remote_command(command: u32) -> bool {
    let Some(send) = media_remote_send_fn() else {
        return false;
    };
    // SAFETY: `send` was resolved from `MediaRemote.framework`; NULL `userInfo` is documented for basic commands.
    unsafe { send(command, std::ptr::null()) != 0 }
}

pub(crate) fn lock_screen() -> ExitCode {
    if !CGPreflightPostEventAccess() {
        return ExitCode::from(PERMISSION_DENIED);
    }
    const KEY_Q: u16 = 12;
    let (Some(down), Some(up)) = (
        CGEvent::new_keyboard_event(None, KEY_Q, true),
        CGEvent::new_keyboard_event(None, KEY_Q, false),
    ) else {
        return ExitCode::FAILURE;
    };
    let modifiers = CGEventFlags::MaskControl | CGEventFlags::MaskCommand;
    for event in [&*down, &*up] {
        CGEvent::set_flags(Some(event), modifiers);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(event));
    }
    ExitCode::SUCCESS
}

pub(crate) fn check_media_permission() -> ExitCode {
    if CGPreflightPostEventAccess() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(PERMISSION_DENIED)
    }
}

pub(crate) fn send_media_key(kind: &str) -> ExitCode {
    if !CGPreflightPostEventAccess() {
        return ExitCode::from(PERMISSION_DENIED);
    }
    let key = match kind {
        "play_pause" => 16,
        "next" => 17,
        "previous" => 18,
        _ => return ExitCode::FAILURE,
    };
    let Ok([down, up]) = build_media_keys(key) else {
        return ExitCode::FAILURE;
    };
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&down));
    std::thread::sleep(std::time::Duration::from_millis(30));
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&up));
    ExitCode::SUCCESS
}

pub(crate) fn build_media_keys(key: isize) -> anyhow::Result<[objc2::rc::Retained<CGEvent>; 2]> {
    use anyhow::Context;
    use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
    use objc2_foundation::NSPoint;

    const NX_SUBTYPE_AUX_CONTROL_BUTTONS: i16 = 8;
    objc2::rc::autoreleasepool(|_| {
        // AppKit stores the auxiliary key code above the down/up phase bits.
        let uptime = NSProcessInfo::processInfo().systemUptime();
        let event = |phase: isize| {
            NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                NSEventType::SystemDefined,
                NSPoint::new(0.0, 0.0),
                NSEventModifierFlags::from_bits_retain(phase as usize),
                uptime,
                0,
                None,
                NX_SUBTYPE_AUX_CONTROL_BUTTONS,
                (key << 16) | phase,
                -1,
            )
            .and_then(|event| event.CGEvent())
            .context("Could not construct the macOS media key event")
        };
        Ok([event(0x0a00)?, event(0x0b00)?])
    })
}

pub(crate) fn settings_name() -> &'static str {
    let version = NSProcessInfo::processInfo().operatingSystemVersion();
    settings_name_for(version.majorVersion, version.minorVersion)
}

fn settings_name_for(major: isize, minor: isize) -> &'static str {
    match (major, minor) {
        (..27, _) => "Accessibility",
        (27, ..3) => "Device Control and Data Access",
        _ => "System & App Protection Override",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_the_permission_name_for_the_macos_version() {
        assert_eq!(settings_name_for(26, 6), "Accessibility");
        assert_eq!(settings_name_for(27, 0), "Device Control and Data Access");
        assert_eq!(settings_name_for(27, 2), "Device Control and Data Access");
        assert_eq!(settings_name_for(27, 3), "System & App Protection Override");
    }

    #[test]
    fn resolves_media_remote_send_command() {
        assert!(media_remote_send_fn().is_some());
    }
}
