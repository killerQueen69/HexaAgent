use std::{ffi::OsString, os::windows::ffi::OsStringExt};
use windows::{
    Win32::System::Com::{COINIT, CoInitializeEx, CoTaskMemFree, CoUninitialize},
    core::{HRESULT, PWSTR},
};

const RPC_E_CHANGED_MODE: HRESULT = HRESULT(0x8001_0106u32 as i32);

/// RAII guard for COM initialization on the current thread.
pub(crate) struct ComGuard(bool);

impl ComGuard {
    /// Initializes COM with `flags`, returning an error if initialization fails.
    pub(crate) fn init(flags: COINIT) -> windows::core::Result<Self> {
        // SAFETY: `CoInitializeEx` has no preconditions; paired with `CoUninitialize` in `Drop`.
        unsafe { CoInitializeEx(None, flags) }.ok()?;
        Ok(Self(true))
    }

    /// Initializes COM with `flags`, succeeding without taking ownership if the thread
    /// is already initialized in a different apartment mode (`RPC_E_CHANGED_MODE`).
    pub(crate) fn init_or_existing(flags: COINIT) -> windows::core::Result<Self> {
        // SAFETY: `CoInitializeEx` has no preconditions; paired with `CoUninitialize` only on success.
        let status = unsafe { CoInitializeEx(None, flags) };
        if status == RPC_E_CHANGED_MODE {
            return Ok(Self(false));
        }
        status.ok()?;
        Ok(Self(true))
    }

    /// Initializes COM with `flags`, recording whether `Drop` must call `CoUninitialize`.
    pub(crate) fn init_best_effort(flags: COINIT) -> Self {
        // SAFETY: `CoInitializeEx` has no preconditions; paired with `CoUninitialize` only on success.
        Self(unsafe { CoInitializeEx(None, flags) }.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Paired with a successful `CoInitializeEx` on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Converts a COM-allocated wide string to `String` and always frees it with `CoTaskMemFree`.
///
/// # Safety
/// `raw` must be a valid NUL-terminated UTF-16 string allocated by COM (`CoTaskMemAlloc`) or null.
pub(crate) unsafe fn take_co_string(raw: PWSTR) -> anyhow::Result<String> {
    // SAFETY: Caller guarantees `raw` is a valid COM-allocated NUL-terminated UTF-16 string.
    let result = unsafe { raw.to_string() };
    // SAFETY: Caller guarantees `raw` was allocated with COM task memory (or is null).
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    Ok(result?)
}

/// Converts a COM-allocated wide string to `OsString` and always frees it with `CoTaskMemFree`.
///
/// # Safety
/// `raw` must be a valid non-null NUL-terminated UTF-16 string allocated by COM (`CoTaskMemAlloc`).
pub(crate) unsafe fn take_co_os_string(raw: PWSTR) -> OsString {
    // SAFETY: Caller guarantees `raw` is a valid non-null NUL-terminated UTF-16 string.
    let value = OsString::from_wide(unsafe { raw.as_wide() });
    // SAFETY: Caller guarantees `raw` was allocated with COM task memory.
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    value
}
