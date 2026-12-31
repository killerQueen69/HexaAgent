use super::Target;
use anyhow::{Context, Result, bail, ensure};
use objc2::{rc::Retained, rc::autoreleasepool};
use objc2_app_kit::{
    NSApplicationActivationOptions, NSApplicationActivationPolicy, NSRunningApplication,
};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFGetTypeID, CFNumber, CFRetained, CFString, CFType, CFUUID,
    CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGDisplayBounds, CGError, CGGetActiveDisplayList, CGMainDisplayID, CGRectContainsPoint,
    CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, kCGWindowOwnerPID,
};
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateSystemWide() -> *mut CFType;
    fn AXUIElementCreateApplication(pid: i32) -> *mut CFType;
    fn AXUIElementGetPid(element: *const CFType, pid: *mut i32) -> i32;
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementSetMessagingTimeout(element: *const CFType, seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: *const CFType,
        attribute: *const CFString,
        value: *mut *mut CFType,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: *const CFType,
        attribute: *const CFString,
        value: *const CFType,
    ) -> i32;
    fn AXUIElementPerformAction(element: *const CFType, action: *const CFString) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetValue(value: *const CFType, kind: u32, out: *mut c_void) -> u8;
}

#[link(name = "ColorSync", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *mut CFUUID;
}

fn check_access() -> Result<()> {
    // SAFETY: AXIsProcessTrusted has no preconditions.
    let trusted = unsafe { AXIsProcessTrusted() } != 0;
    ensure!(
        trusted,
        "Allow HexaAgent in System Settings -> Privacy & Security -> Accessibility, then refresh."
    );
    Ok(())
}

struct App {
    id: String,
    name: String,
    native: Retained<NSRunningApplication>,
}

impl App {
    fn from_running(native: Retained<NSRunningApplication>) -> Option<Self> {
        if native.activationPolicy() != NSApplicationActivationPolicy::Regular
            || native.processIdentifier() as u32 == std::process::id()
        {
            return None;
        }
        let id = native
            .bundleIdentifier()
            .or_else(|| native.executableURL()?.path())?
            .to_string();
        let name = native.localizedName()?.to_string();
        Some(Self { id, name, native })
    }
}

pub(super) struct PreviousFocus {
    pid: i32,
    app: CFRetained<CFType>,
    window: Option<CFRetained<CFType>>,
}

fn apps() -> Vec<App> {
    // Enumerate live PIDs directly; `NSWorkspace.sharedWorkspace.runningApplications` freezes
    // in headless sidecars that never run an AppKit main run loop.
    // SAFETY: `proc_listallpids(NULL, 0)` returns the current process count.
    let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    let mut pids = vec![0i32; count as usize + 64];
    // SAFETY: `pids` has writable space for `pids.len() * size_of::<i32>()` bytes.
    let n = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr().cast(),
            (pids.len() * std::mem::size_of::<i32>()) as libc::c_int,
        )
    };
    if n <= 0 {
        return Vec::new();
    }
    pids.truncate((n as usize).min(pids.len()));
    pids.into_iter()
        .filter(|&pid| pid > 0)
        .filter_map(|pid| {
            let native = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
            App::from_running(native)
        })
        .collect()
}

fn is_ax_element(value: &CFType) -> bool {
    // SAFETY: AXUIElementGetTypeID has no preconditions.
    CFGetTypeID(Some(value)) == unsafe { AXUIElementGetTypeID() }
}

fn ax_system_wide() -> Option<CFRetained<CFType>> {
    // SAFETY: AXUIElementCreateSystemWide returns a +1 owned AXUIElementRef or null.
    let element = NonNull::new(unsafe { AXUIElementCreateSystemWide() })?;
    // SAFETY: `element` is a newly created +1 Core Foundation object.
    let element = unsafe { CFRetained::from_raw(element) };
    // SAFETY: `element` is a valid AXUIElementRef.
    unsafe { AXUIElementSetMessagingTimeout(&*element, 0.4) };
    Some(element)
}

fn ax_pid(element: &CFType) -> Option<i32> {
    let mut pid = 0i32;
    // SAFETY: `element` is a verified AXUIElementRef and `pid` is a valid out-pointer.
    let status = unsafe { AXUIElementGetPid(element, &mut pid) };
    (status == 0 && pid > 0).then_some(pid)
}

fn focused_window(app: &CFType) -> Option<CFRetained<CFType>> {
    attribute(app, "AXFocusedWindow")
        .filter(|el| is_ax_element(el))
        .or_else(|| attribute(app, "AXMainWindow").filter(|el| is_ax_element(el)))
}

fn is_regular_other_app(pid: i32) -> bool {
    if pid <= 0 || pid as u32 == std::process::id() {
        return false;
    }
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .is_some_and(|native| native.activationPolicy() == NSApplicationActivationPolicy::Regular)
}

fn capture_via_ax() -> Option<PreviousFocus> {
    let system = ax_system_wide()?;
    let app = attribute(&system, "AXFocusedApplication").filter(|el| is_ax_element(el))?;
    let pid = ax_pid(&app)?;
    if !is_regular_other_app(pid) {
        return None;
    }
    // SAFETY: `app` is a verified AXUIElementRef.
    unsafe { AXUIElementSetMessagingTimeout(&*app, 0.4) };
    let window = focused_window(&app);
    Some(PreviousFocus { pid, app, window })
}

fn capture_via_window_list() -> Option<PreviousFocus> {
    let visible = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        0,
    )?;
    // SAFETY: CGWindowListCopyWindowInfo returns an array of Core Foundation dictionaries.
    let visible = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(visible) };
    // SAFETY: Core Graphics window info keys are immutable framework CFString constants.
    let (pid_key, layer_key, alpha_key, bounds_key) = unsafe {
        (
            kCGWindowOwnerPID,
            kCGWindowLayer,
            kCGWindowAlpha,
            kCGWindowBounds,
        )
    };
    for entry in visible.iter() {
        let Ok(info) = entry.downcast::<CFDictionary>() else {
            continue;
        };
        // SAFETY: Window info keys are CFStrings and values are Core Foundation objects.
        let info = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(info) };
        let number = |key| info.get(key)?.downcast::<CFNumber>().ok();
        let Some(pid) = number(pid_key).and_then(|pid| pid.as_i32()) else {
            continue;
        };
        if !is_regular_other_app(pid)
            || number(layer_key).and_then(|layer| layer.as_i32()) != Some(0)
            || number(alpha_key).and_then(|alpha| alpha.as_f64()) == Some(0.0)
        {
            continue;
        }
        let Ok(app) = ax_app_pid(pid) else {
            continue;
        };
        let window = info
            .get(bounds_key)
            .and_then(|value| value.downcast::<CFDictionary>().ok())
            .and_then(|dictionary| {
                let mut bounds = CGRect::default();
                // SAFETY: `dictionary` is a valid CFDictionary and `bounds` is a valid out-pointer.
                unsafe { CGRectMakeWithDictionaryRepresentation(Some(&dictionary), &mut bounds) }
                    .then_some(bounds)
            })
            .and_then(|bounds| {
                windows(&app)
                    .into_iter()
                    .find(|w| read_bounds(w).is_some_and(|frame| same_bounds(frame, bounds)))
            })
            .or_else(|| focused_window(&app));
        return Some(PreviousFocus { pid, app, window });
    }
    None
}

pub(super) fn capture() -> Option<PreviousFocus> {
    autoreleasepool(|_| capture_via_ax().or_else(capture_via_window_list))
}

fn ax_app_pid(pid: i32) -> Result<CFRetained<CFType>> {
    // SAFETY: AXUIElementCreateApplication returns a +1 owned AXUIElementRef or null.
    let raw = unsafe { AXUIElementCreateApplication(pid) };
    let element = NonNull::new(raw).context("App is no longer available.")?;
    // SAFETY: `element` is a newly created +1 Core Foundation object from AXUIElementCreateApplication.
    let element = unsafe { CFRetained::from_raw(element) };
    // SAFETY: `element` is a valid AXUIElementRef.
    unsafe { AXUIElementSetMessagingTimeout(&*element, 0.4) };
    Ok(element)
}

fn ax_app(app: &App) -> Result<CFRetained<CFType>> {
    ax_app_pid(app.native.processIdentifier())
}

fn attribute(element: &CFType, name: &str) -> Option<CFRetained<CFType>> {
    let name = CFString::from_str(name);
    let mut value = ptr::null_mut();
    // SAFETY: `element` and `name` are valid CF objects; `value` receives a +1 owned CFTypeRef on success.
    let status = unsafe { AXUIElementCopyAttributeValue(element, &*name, &mut value) };
    let value = NonNull::new(value).map(|ptr| {
        // SAFETY: `ptr` is a +1 owned CFTypeRef written by AXUIElementCopyAttributeValue.
        unsafe { CFRetained::from_raw(ptr) }
    });
    value.filter(|_| status == 0)
}

fn set_flag(element: &CFType, name: &str, flag: bool) -> i32 {
    let name = CFString::from_str(name);
    let value: &CFType = CFBoolean::new(flag).as_ref();
    // SAFETY: `element`, `name`, and `value` are valid Core Foundation objects for the duration of the call.
    unsafe { AXUIElementSetAttributeValue(element, &*name, value) }
}

fn windows(app: &CFType) -> Vec<CFRetained<CFType>> {
    attribute(app, "AXWindows")
        .and_then(|value| value.downcast::<CFArray>().ok())
        .map(|windows| {
            // SAFETY: AXWindows contains Core Foundation objects owned by the array.
            let windows = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(windows) };
            // SAFETY: AXUIElementGetTypeID has no preconditions.
            let ax_type = unsafe { AXUIElementGetTypeID() };
            windows
                .iter()
                .filter(|window| CFGetTypeID(Some(window)) == ax_type)
                .collect()
        })
        .unwrap_or_default()
}

fn title(window: &CFType) -> Option<String> {
    attribute(window, "AXTitle")?
        .downcast_ref::<CFString>()
        .map(ToString::to_string)
        .filter(|name| !name.trim().is_empty())
}

fn focus(
    native: &NSRunningApplication,
    app: &CFType,
    window: Option<&CFType>,
    best_effort_window: bool,
) -> Result<()> {
    if native.isHidden() {
        let _ = native.unhide();
    }
    if let Some(window) = window {
        if attribute(window, "AXMinimized")
            .and_then(|value| value.downcast::<CFBoolean>().ok())
            .is_some_and(|value| value.as_bool())
        {
            let restored = set_flag(window, "AXMinimized", false) == 0;
            if !best_effort_window {
                ensure!(restored, "Could not restore the window.");
            }
        }
        let raise = CFString::from_str("AXRaise");
        // SAFETY: `window` is a valid AXUIElementRef and `raise` is a valid CFString.
        let raised = unsafe { AXUIElementPerformAction(window, &*raise) } == 0;
        if !best_effort_window {
            ensure!(raised, "Could not raise the window.");
        }
    }
    let ax_ok = set_flag(app, "AXFrontmost", true) == 0;
    #[allow(deprecated)]
    let ns_ok =
        native.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
    ensure!(ax_ok || ns_ok, "macOS could not focus the app.");
    if let Some(window) = window {
        let raise = CFString::from_str("AXRaise");
        // SAFETY: `window` is a valid AXUIElementRef and `raise` is a valid CFString.
        let _ = unsafe { AXUIElementPerformAction(window, &*raise) };
        // Some apps expose a read-only AXMain attribute but support AXRaise.
        let _ = set_flag(window, "AXMain", true);
    }
    Ok(())
}

struct Display {
    id: String,
    name: String,
    bounds: CGRect,
}

fn displays() -> Result<Vec<Display>> {
    let mut count = 0;
    // SAFETY: Passing max_displays = 0 and null queries the active display count into `count`.
    let count_status = unsafe { CGGetActiveDisplayList(0, ptr::null_mut(), &mut count) };
    ensure!(
        count_status == CGError::Success,
        "Could not read connected displays."
    );
    let mut ids = vec![0; count as usize];
    // SAFETY: `ids` has capacity for `count` display IDs.
    let list_status = unsafe { CGGetActiveDisplayList(count, ids.as_mut_ptr(), &mut count) };
    ensure!(
        list_status == CGError::Success,
        "Could not read connected displays."
    );
    Ok(ids
        .into_iter()
        .take(count as usize)
        .enumerate()
        .filter_map(|(index, display)| {
            // SAFETY: Returns a +1 owned CFUUIDRef or null for the given display ID.
            let ptr = NonNull::new(unsafe { CGDisplayCreateUUIDFromDisplayID(display) })?;
            // SAFETY: `ptr` is a newly created +1 CFUUIDRef from CGDisplayCreateUUIDFromDisplayID.
            let uuid = unsafe { CFRetained::from_raw(ptr) };
            let id = CFUUID::new_string(None, Some(&uuid))?.to_string();
            let bounds = CGDisplayBounds(display);
            let name = format!(
                "{} ({} x {})",
                if display == CGMainDisplayID() {
                    "Main display".into()
                } else {
                    format!("Display {}", index + 1)
                },
                bounds.size.width,
                bounds.size.height
            );
            Some(Display { id, name, bounds })
        })
        .collect())
}

fn read_bounds(window: &CFType) -> Option<CGRect> {
    let position = attribute(window, "AXPosition")?;
    let size = attribute(window, "AXSize")?;
    let mut bounds = CGRect::default();
    // SAFETY: AXValueGetValue writes the documented native value (CGPoint / CGSize) for the verified AXValueRef.
    unsafe {
        if CFGetTypeID(Some(&position)) != AXValueGetTypeID()
            || CFGetTypeID(Some(&size)) != AXValueGetTypeID()
            || AXValueGetValue(
                &*position,
                1,
                ptr::from_mut::<CGPoint>(&mut bounds.origin).cast(),
            ) == 0
            || AXValueGetValue(&*size, 2, ptr::from_mut::<CGSize>(&mut bounds.size).cast()) == 0
        {
            return None;
        }
    }
    Some(bounds)
}

fn same_bounds(a: CGRect, b: CGRect) -> bool {
    (a.origin.x - b.origin.x).abs() <= 2.0
        && (a.origin.y - b.origin.y).abs() <= 2.0
        && (a.size.width - b.size.width).abs() <= 2.0
        && (a.size.height - b.size.height).abs() <= 2.0
}

fn focus_display(display: &Display, apps: &[App]) -> Result<()> {
    let visible = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        0,
    )
    .context("Could not read visible windows.")?;
    // SAFETY: CGWindowListCopyWindowInfo returns an array of Core Foundation dictionaries.
    let visible = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(visible) };
    // SAFETY: Core Graphics window info keys are immutable framework CFString constants.
    let (pid_key, layer_key, alpha_key, bounds_key) = unsafe {
        (
            kCGWindowOwnerPID,
            kCGWindowLayer,
            kCGWindowAlpha,
            kCGWindowBounds,
        )
    };
    // Core Graphics returns front-to-back order and bounds without screen capture.
    for entry in visible.iter() {
        let Ok(info) = entry.downcast::<CFDictionary>() else {
            continue;
        };
        // SAFETY: Window info keys are CFStrings and values are Core Foundation objects.
        let info = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(info) };
        let number = |key| info.get(key)?.downcast::<CFNumber>().ok();
        let Some(pid) = number(pid_key).and_then(|pid| pid.as_i32()) else {
            continue;
        };
        let Some(app) = apps
            .iter()
            .find(|app| app.native.processIdentifier() == pid)
        else {
            continue;
        };
        if number(layer_key).and_then(|layer| layer.as_i32()) != Some(0)
            || number(alpha_key).and_then(|alpha| alpha.as_f64()) == Some(0.0)
        {
            continue;
        }
        let Some(dictionary) = info
            .get(bounds_key)
            .and_then(|value| value.downcast::<CFDictionary>().ok())
        else {
            continue;
        };
        let mut bounds = CGRect::default();
        // SAFETY: `dictionary` is a valid CFDictionary and `bounds` is a valid out-pointer.
        if !unsafe { CGRectMakeWithDictionaryRepresentation(Some(&dictionary), &mut bounds) } {
            continue;
        }
        if !CGRectContainsPoint(display.bounds, bounds.mid()) {
            continue;
        }
        let ax = ax_app(app)?;
        let mut candidates = windows(&ax)
            .into_iter()
            .filter(|window| read_bounds(window).is_some_and(|frame| same_bounds(frame, bounds)));
        if let Some(window) = candidates.next()
            && candidates.next().is_none()
        {
            return focus(&app.native, &ax, Some(&window), false);
        }
    }
    bail!("No focusable window on the selected display.")
}

pub(super) fn targets() -> Result<Vec<Target>> {
    check_access()?;
    autoreleasepool(|_| {
        let mut targets = Vec::new();
        for app in apps() {
            targets.push(Target::App {
                app: app.id.clone(),
                name: app.name.clone(),
            });
            if let Ok(ax) = ax_app(&app) {
                targets.extend(windows(&ax).into_iter().filter_map(|window| {
                    Some(Target::Window {
                        app: app.id.clone(),
                        name: app.name.clone(),
                        title: title(&window)?,
                    })
                }));
            }
        }
        targets.extend(displays()?.into_iter().map(|display| Target::Display {
            id: display.id,
            name: display.name,
        }));
        Ok(targets)
    })
}

pub(super) fn activate(target: &Target) -> Result<()> {
    check_access()?;
    autoreleasepool(|_| {
        let apps = apps();
        match target {
            Target::Display { id, .. } => {
                let display = displays()?
                    .into_iter()
                    .find(|display| &display.id == id)
                    .context("Selected display is disconnected.")?;
                focus_display(&display, &apps)
            }
            Target::App { app, .. } => {
                let app = apps
                    .iter()
                    .find(|running| &running.id == app)
                    .context("Selected app is no longer running.")?;
                let ax = ax_app(app)?;
                focus(&app.native, &ax, None, false)
            }
            Target::Window {
                app,
                title: selected,
                ..
            } => {
                let mut found = None;
                for app in apps.iter().filter(|running| &running.id == app) {
                    let ax = ax_app(app)?;
                    for window in windows(&ax) {
                        if title(&window).as_ref() == Some(selected) {
                            ensure!(
                                found.is_none(),
                                "Multiple windows match the selected target."
                            );
                            found = Some((app.native.clone(), ax.clone(), window));
                        }
                    }
                }
                let (native, ax, window) =
                    found.context("Selected window is no longer open or its title changed.")?;
                focus(&native, &ax, Some(&window), false)
            }
        }
    })
}

pub(super) fn restore(previous: &PreviousFocus) -> Result<()> {
    check_access()?;
    autoreleasepool(|_| {
        let native = NSRunningApplication::runningApplicationWithProcessIdentifier(previous.pid)
            .context("Previous app is no longer running.")?;
        focus(&native, &previous.app, previous.window.as_deref(), true)
    })
}
