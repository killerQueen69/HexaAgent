use anyhow::{Context, Result, ensure};
use objc2::{
    msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject},
};
use objc2_foundation::{NSBundle, NSError, NSHomeDirectory, NSProcessInfo};
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
};

#[link(name = "ServiceManagement", kind = "framework")]
unsafe extern "C" {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginStartup {
    Enabled,
    NeedsApproval,
    NotRegistered,
    CopyToApplications,
    Unknown,
}

impl LoginStartup {
    pub fn read() -> Self {
        let home = NSHomeDirectory().to_string();
        let Some(service) = AnyClass::get(c"SMAppService") else {
            return Self::Unknown;
        };
        let bundle = NSBundle::mainBundle().bundlePath().to_string();
        let app = Path::new(&bundle);
        if !app.starts_with("/Applications")
            && !app.starts_with(Path::new(&home).join("Applications"))
        {
            return Self::CopyToApplications;
        }
        let Some(service) = main_app_service(service) else {
            return Self::Unknown;
        };
        // SAFETY: The main service is retained and status returns an NSInteger.
        match unsafe { msg_send![&*service, status] } {
            0isize | 3 => Self::NotRegistered,
            1 => Self::Enabled,
            2 => Self::NeedsApproval,
            _ => Self::Unknown,
        }
    }
}

fn main_app_service(class: &AnyClass) -> Option<Retained<AnyObject>> {
    // SAFETY: The class accessor returns an object that objc2 retains.
    unsafe { msg_send![class, mainAppService] }
}

pub fn set_login(enabled: bool) -> Result<()> {
    let service = AnyClass::get(c"SMAppService")
        .and_then(main_app_service)
        .context("Login item registration is unavailable")?;
    // SAFETY: Both SMAppService methods take an NSError out parameter and return a BOOL.
    let result: std::result::Result<(), Retained<NSError>> = unsafe {
        if enabled {
            msg_send![&*service, registerAndReturnError: _]
        } else {
            msg_send![&*service, unregisterAndReturnError: _]
        }
    };
    result.map_err(|error| anyhow::anyhow!("{}", error.localizedDescription()))
}

pub fn open_notification_settings() -> Result<()> {
    open_settings("com.apple.preference.notifications")
}

#[allow(dead_code)]
pub fn open_sound_settings() -> Result<()> {
    open_settings("com.apple.preference.sound?input")
}

pub fn has_local_network_settings() -> bool {
    NSProcessInfo::processInfo()
        .operatingSystemVersion()
        .majorVersion
        >= 15
}

pub fn open_local_network_settings() -> Result<()> {
    if NSProcessInfo::processInfo()
        .operatingSystemVersion()
        .majorVersion
        >= 27
    {
        // The Local Network anchor drops back to the overview on macOS 27.2.
        open_settings("com.apple.settings.PrivacySecurity.extension")
    } else {
        open_privacy("Privacy_LocalNetwork")
    }
}

const DEVICE_CONTROL_STAMP_FILE: &str = "macos-device-control.json";

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct DeviceControlStamp {
    fingerprint: String,
    granted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReconcileAction {
    None,
    ResetOnly,
    ResetAndPrompt,
}

fn device_control_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn decide_device_control_reconcile(
    previous: Option<&DeviceControlStamp>,
    current_fingerprint: &str,
    currently_granted: bool,
    upgraded_from_running: bool,
    already_configured: bool,
    feature_needs_access: bool,
) -> ReconcileAction {
    if currently_granted {
        return ReconcileAction::None;
    }
    match previous {
        Some(prev) if prev.fingerprint == current_fingerprint => ReconcileAction::None,
        Some(prev) => {
            if prev.granted || feature_needs_access {
                ReconcileAction::ResetAndPrompt
            } else {
                ReconcileAction::ResetOnly
            }
        }
        None if upgraded_from_running || already_configured => {
            if feature_needs_access {
                ReconcileAction::ResetAndPrompt
            } else {
                ReconcileAction::ResetOnly
            }
        }
        None => ReconcileAction::None,
    }
}

fn load_device_control_stamp(config_path: &Path) -> Option<DeviceControlStamp> {
    let bytes = fs::read(config_path.with_file_name(DEVICE_CONTROL_STAMP_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_device_control_stamp(config_path: &Path, stamp: &DeviceControlStamp) {
    if let Ok(bytes) = serde_json::to_vec(stamp) {
        let _ = crate::atomic_file::replace(
            &config_path.with_file_name(DEVICE_CONTROL_STAMP_FILE),
            &bytes,
        );
    }
}

fn ax_is_process_trusted() -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
    }
    // SAFETY: AXIsProcessTrusted takes no arguments and has no preconditions.
    unsafe { AXIsProcessTrusted() != 0 }
}

fn device_control_granted() -> bool {
    let post_event = match media_permission_granted() {
        Some(granted) => granted,
        None => objc2_core_graphics::CGPreflightPostEventAccess(),
    };
    post_event && ax_is_process_trusted()
}

fn app_bundle_id() -> Option<String> {
    let bundle = NSBundle::mainBundle();
    if !bundle.bundlePath().to_string().ends_with(".app") {
        return None;
    }
    bundle.bundleIdentifier().map(|id| id.to_string())
}

fn reset_device_control_tcc() -> bool {
    let Some(bundle_id) = app_bundle_id() else {
        return false;
    };
    let mut any_ok = false;
    for service in ["Accessibility", "PostEvent"] {
        if let Ok(status) = Command::new("/usr/bin/tccutil")
            .args(["reset", service, &bundle_id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            && status.success()
        {
            any_ok = true;
        }
    }
    any_ok
}

pub fn request_device_control_access() -> bool {
    use std::ffi::c_void;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        static kAXTrustedCheckOptionPrompt: *const c_void;
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> u8;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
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

    // SAFETY: Builds a 1-entry CFDictionary `{ kAXTrustedCheckOptionPrompt: kCFBooleanTrue }`
    // using CoreFoundation's standard callbacks, passes it to AXIsProcessTrustedWithOptions,
    // and releases the owned CFDictionary immediately after.
    unsafe {
        let keys = [kAXTrustedCheckOptionPrompt];
        let values = [kCFBooleanTrue];
        let dict = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        );
        if dict.is_null() {
            return objc2_core_graphics::CGRequestPostEventAccess();
        }
        let trusted = AXIsProcessTrustedWithOptions(dict) != 0;
        CFRelease(dict);
        trusted
    }
}

/// Clears stale ad-hoc Accessibility/PostEvent TCC entries after an in-place upgrade
/// so macOS registers the new binary instead of leaving an unusable old entry in Settings.
pub fn reconcile_device_control_on_startup(
    config_path: &Path,
    upgraded_from_running: bool,
    already_configured: bool,
    feature_needs_access: bool,
) {
    let _guard = device_control_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let fingerprint = crate::instance::current_fingerprint();
    let granted = device_control_granted();
    let previous = load_device_control_stamp(config_path);
    match decide_device_control_reconcile(
        previous.as_ref(),
        &fingerprint,
        granted,
        upgraded_from_running,
        already_configured,
        feature_needs_access,
    ) {
        ReconcileAction::None => {}
        ReconcileAction::ResetOnly => {
            reset_device_control_tcc();
        }
        ReconcileAction::ResetAndPrompt => {
            reset_device_control_tcc();
            request_device_control_access();
        }
    }
    let next = DeviceControlStamp {
        fingerprint,
        granted,
    };
    if previous.as_ref() != Some(&next) {
        save_device_control_stamp(config_path, &next);
    }
}

pub fn record_device_control_granted(config_path: &Path) {
    let _guard = device_control_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let next = DeviceControlStamp {
        fingerprint: crate::instance::current_fingerprint(),
        granted: true,
    };
    if load_device_control_stamp(config_path).as_ref() != Some(&next) {
        save_device_control_stamp(config_path, &next);
    }
}

pub fn open_media_permissions() -> Result<()> {
    {
        let _guard = device_control_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !device_control_granted() {
            request_device_control_access();
        }
    }
    open_privacy("Privacy_Accessibility")
}

pub fn missing_media_permission() -> Option<&'static str> {
    let granted = match media_permission_granted() {
        Some(granted) => granted,
        None => objc2_core_graphics::CGPreflightPostEventAccess(),
    };
    (!granted).then(crate::macos_key_access::settings_name)
}

pub fn open_automation_permissions() -> Result<()> {
    open_privacy("Privacy_Automation")
}

pub fn media_permission_granted() -> Option<bool> {
    // Core Graphics can cache the old permission in the resident application.
    let result = Command::new(std::env::current_exe().ok()?)
        .arg(crate::macos_key_access::CHECK_MEDIA_ARG)
        .status()
        .ok()?;
    match result.code()? {
        0 => Some(true),
        code if code == i32::from(crate::macos_key_access::PERMISSION_DENIED) => Some(false),
        _ => None,
    }
}

pub fn automation_permission_granted() -> Option<bool> {
    use std::{ffi::c_void, ptr};

    #[repr(C)]
    struct Descriptor {
        kind: u32,
        handle: *mut c_void,
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn AECreateDesc(
            kind: u32,
            data: *const c_void,
            size: isize,
            output: *mut Descriptor,
        ) -> i16;
        fn AEDisposeDesc(desc: *mut Descriptor) -> i16;
        fn AEDeterminePermissionToAutomateTarget(
            target: *const Descriptor,
            class: u32,
            event: u32,
            prompt: u8,
        ) -> i32;
    }

    const SYSTEM_EVENTS: &[u8] = b"com.apple.systemevents";
    const APPLICATION_BUNDLE_ID: u32 = u32::from_be_bytes(*b"bund");
    const ALL_EVENTS: u32 = u32::from_be_bytes(*b"****");
    let mut target = Descriptor {
        kind: 0,
        handle: ptr::null_mut(),
    };
    // SAFETY: The descriptor is initialized and disposed by Apple Events.
    // The permission query neither requests consent nor sends an Apple event.
    unsafe {
        if AECreateDesc(
            APPLICATION_BUNDLE_ID,
            SYSTEM_EVENTS.as_ptr().cast(),
            SYSTEM_EVENTS.len() as isize,
            &mut target,
        ) != 0
        {
            return None;
        }
        let result = AEDeterminePermissionToAutomateTarget(&target, ALL_EVENTS, ALL_EVENTS, 0);
        let _ = AEDisposeDesc(&mut target);
        match result {
            0 => Some(true),
            -1743 | -1744 => Some(false),
            _ => None,
        }
    }
}

pub fn open_login_items() -> Result<()> {
    if let Some(service) = AnyClass::get(c"SMAppService") {
        // SAFETY: This is a no-argument class method with a void return.
        let _: () = unsafe { msg_send![service, openSystemSettingsLoginItems] };
        Ok(())
    } else {
        open_settings("com.apple.preference.users")
    }
}

fn open_privacy(anchor: &str) -> Result<()> {
    let pane = if NSProcessInfo::processInfo()
        .operatingSystemVersion()
        .majorVersion
        >= 13
    {
        "com.apple.settings.PrivacySecurity.extension"
    } else {
        "com.apple.preference.security"
    };
    open_settings(&format!("{pane}?{anchor}"))
}

fn open_settings(pane: &str) -> Result<()> {
    let status = Command::new("/usr/bin/open")
        .arg(format!("x-apple.systempreferences:{pane}"))
        .status()?;
    ensure!(status.success(), "Could not open System Settings");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn granted_permission_never_resets_or_prompts() {
        let prev = DeviceControlStamp {
            fingerprint: "0.0.1|old".into(),
            granted: true,
        };
        assert_eq!(
            decide_device_control_reconcile(Some(&prev), "0.0.2|new", true, true, true, true),
            ReconcileAction::None
        );
    }

    #[test]
    fn same_binary_does_not_repeat_reset_or_prompt() {
        let prev = DeviceControlStamp {
            fingerprint: "0.0.2|same".into(),
            granted: false,
        };
        assert_eq!(
            decide_device_control_reconcile(Some(&prev), "0.0.2|same", false, false, true, true),
            ReconcileAction::None
        );
    }

    #[test]
    fn upgraded_binary_resets_and_prompts_when_previously_granted_or_needed() {
        let prev_granted = DeviceControlStamp {
            fingerprint: "0.0.1|old".into(),
            granted: true,
        };
        assert_eq!(
            decide_device_control_reconcile(
                Some(&prev_granted),
                "0.0.2|new",
                false,
                true,
                true,
                false
            ),
            ReconcileAction::ResetAndPrompt
        );

        let prev_ungranted = DeviceControlStamp {
            fingerprint: "0.0.1|old".into(),
            granted: false,
        };
        assert_eq!(
            decide_device_control_reconcile(
                Some(&prev_ungranted),
                "0.0.2|new",
                false,
                false,
                true,
                true
            ),
            ReconcileAction::ResetAndPrompt
        );
        assert_eq!(
            decide_device_control_reconcile(
                Some(&prev_ungranted),
                "0.0.2|new",
                false,
                false,
                true,
                false
            ),
            ReconcileAction::ResetOnly
        );
    }

    #[test]
    fn upgrade_from_pre_stamp_version_resets_stale_entry() {
        assert_eq!(
            decide_device_control_reconcile(None, "0.0.2|new", false, true, true, true),
            ReconcileAction::ResetAndPrompt
        );
        assert_eq!(
            decide_device_control_reconcile(None, "0.0.2|new", false, false, true, false),
            ReconcileAction::ResetOnly
        );
    }

    #[test]
    fn fresh_install_does_not_reset_or_prompt() {
        assert_eq!(
            decide_device_control_reconcile(None, "0.0.2|fresh", false, false, false, false),
            ReconcileAction::None
        );
    }
}
