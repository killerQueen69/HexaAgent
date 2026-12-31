//! Read-only Windows camera usage and app attribution from ConsentStore\webcam.
use super::{
    Capture, windows_consent_active, windows_non_packaged_app_name, windows_packaged_app_name,
};
use crate::agent::Message;
use anyhow::Result;
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, HANDLE,
            WAIT_OBJECT_0,
        },
        System::{
            Registry::{
                HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_NOTIFY, KEY_READ,
                REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME, REG_QWORD, RegCloseKey,
                RegEnumKeyExW, RegNotifyChangeKeyValue, RegOpenKeyExW, RegQueryValueExW,
            },
            Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
        },
    },
    core::{PCWSTR, PWSTR},
};

const WEBCAM_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\webcam";
const CONSENT_STORE_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore";
const WEBCAM_SUBKEY: &str = "webcam";

pub(super) fn read() -> Capture {
    let mut clients = BTreeSet::new();
    let hkcu_ok = collect_from_root(HKEY_CURRENT_USER, &mut clients);
    let hklm_ok = collect_from_root(HKEY_LOCAL_MACHINE, &mut clients);
    // Standard users always own HKCU; do not report `unknown` if only HKLM denies access.
    Capture {
        clients,
        complete: hkcu_ok || hklm_ok,
    }
}

struct OwnedHandle(HANDLE);

// SAFETY: Win32 event handles can be signaled and waited on across threads.
unsafe impl Send for OwnedHandle {}
// SAFETY: Concurrent `SetEvent` and `WaitForMultipleObjects` on an event handle is thread-safe.
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned Win32 handle created by `CreateEventW`.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

pub(super) struct Watch {
    stop: Option<Arc<OwnedHandle>>,
    thread: Option<thread::JoinHandle<()>>,
    complete: Arc<AtomicBool>,
}

struct RootWatch {
    consent_store: RegKey,
    webcam: Option<RegKey>,
    consent_changed: OwnedHandle,
    webcam_changed: OwnedHandle,
}

impl Watch {
    pub(super) fn new(tx: mpsc::Sender<Message>) -> Result<Self> {
        let mut roots = Vec::new();
        let mut complete = true;
        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            let consent_store = match open_key_with_access(root, CONSENT_STORE_KEY, KEY_NOTIFY) {
                Ok(Some(key)) => key,
                Ok(None) | Err(()) => {
                    complete = false;
                    continue;
                }
            };
            let webcam = match open_key_with_access(consent_store.0, WEBCAM_SUBKEY, KEY_NOTIFY) {
                Ok(webcam) => webcam,
                Err(()) => {
                    complete = false;
                    None
                }
            };
            roots.push(RootWatch {
                consent_store,
                webcam,
                // SAFETY: Creates unnamed auto-reset events for registry notifications.
                consent_changed: OwnedHandle(unsafe {
                    CreateEventW(None, false, false, PCWSTR::null())
                }?),
                // SAFETY: Creates unnamed auto-reset events for registry notifications.
                webcam_changed: OwnedHandle(unsafe {
                    CreateEventW(None, false, false, PCWSTR::null())
                }?),
            });
        }
        anyhow::ensure!(
            !roots.is_empty(),
            "Could not watch Windows webcam ConsentStore keys"
        );
        // SAFETY: Creates an unnamed manual-reset Win32 event object.
        let stop = Arc::new(OwnedHandle(unsafe {
            CreateEventW(None, true, false, PCWSTR::null())
        }?));
        let worker_stop = Arc::clone(&stop);
        let initial_complete = complete;
        let coverage = Arc::new(AtomicBool::new(initial_complete));
        let worker_coverage = Arc::clone(&coverage);
        let thread = thread::Builder::new()
            .name("windows-camera-watch".into())
            .spawn(move || {
                let mut roots = roots;
                loop {
                    let mut handles = vec![worker_stop.0];
                    let mut failed = false;
                    let mut coverage_complete = initial_complete;
                    for root in &mut roots {
                        // SAFETY: The key and event remain alive throughout the asynchronous wait.
                        if unsafe {
                            RegNotifyChangeKeyValue(
                                root.consent_store.0,
                                false,
                                REG_NOTIFY_CHANGE_NAME,
                                root.consent_changed.0,
                                true,
                            )
                        }
                        .0 != 0
                        {
                            failed = true;
                            break;
                        }
                        root.webcam = match open_key_with_access(
                            root.consent_store.0,
                            WEBCAM_SUBKEY,
                            KEY_NOTIFY,
                        ) {
                            Ok(webcam) => webcam,
                            Err(()) => {
                                coverage_complete = false;
                                None
                            }
                        };
                        if let Some(webcam) = &root.webcam {
                            // SAFETY: The key and event remain alive throughout the asynchronous wait.
                            if unsafe {
                                RegNotifyChangeKeyValue(
                                    webcam.0,
                                    true,
                                    REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET,
                                    root.webcam_changed.0,
                                    true,
                                )
                            }
                            .0 != 0
                            {
                                failed = true;
                                break;
                            }
                            handles.push(root.webcam_changed.0);
                        }
                        handles.push(root.consent_changed.0);
                    }
                    if failed {
                        let _ = tx.send(Message::CameraWatchFailed);
                        break;
                    }
                    worker_coverage.store(coverage_complete, Ordering::Release);
                    // SAFETY: All handles are valid and remain owned for the duration of the wait.
                    let waited = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    if waited == WAIT_OBJECT_0 {
                        break;
                    }
                    if waited.0 > WAIT_OBJECT_0.0
                        && (waited.0 - WAIT_OBJECT_0.0) < handles.len() as u32
                    {
                        if tx.send(Message::CameraChanged).is_err() {
                            break;
                        }
                    } else {
                        let _ = tx.send(Message::CameraWatchFailed);
                        break;
                    }
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
            complete: coverage,
        })
    }

    pub(super) fn is_complete(&self) -> bool {
        self.complete.load(Ordering::Acquire)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(stop) = &self.stop {
            // SAFETY: `stop` is kept alive by `Arc<OwnedHandle>` until both sides drop.
            let _ = unsafe { SetEvent(stop.0) };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn collect_from_root(root: HKEY, clients: &mut BTreeSet<Option<String>>) -> bool {
    let webcam_key = match open_key(root, WEBCAM_KEY) {
        Ok(Some(key)) => key,
        Ok(None) => return true,
        Err(()) => return false,
    };
    let mut ok = true;
    for name in enum_subkeys(webcam_key.0) {
        if name.eq_ignore_ascii_case("NonPackaged") {
            match open_key(webcam_key.0, &name) {
                Ok(Some(non_packaged)) => {
                    for app_key_name in enum_subkeys(non_packaged.0) {
                        if let Ok(Some(app_key)) = open_key(non_packaged.0, &app_key_name)
                            && is_key_active(app_key.0)
                        {
                            clients.insert(windows_non_packaged_app_name(&app_key_name));
                        }
                    }
                }
                Ok(None) => {}
                Err(()) => ok = false,
            }
        } else if let Ok(Some(app_key)) = open_key(webcam_key.0, &name)
            && is_key_active(app_key.0)
        {
            clients.insert(windows_packaged_app_name(&name));
        }
    }
    ok
}

fn is_key_active(key: HKEY) -> bool {
    let Some(start) = read_qword(key, "LastUsedTimeStart") else {
        return false;
    };
    let stop = read_qword(key, "LastUsedTimeStop").unwrap_or(0);
    windows_consent_active(start, stop)
}

struct RegKey(HKEY);

// SAFETY: Win32 registry HKEY handles can be watched and closed from a dedicated thread.
unsafe impl Send for RegKey {}

impl Drop for RegKey {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned registry key opened by `RegOpenKeyExW`.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_key(root: HKEY, subkey: &str) -> Result<Option<RegKey>, ()> {
    open_key_with_access(root, subkey, KEY_READ)
}

fn open_key_with_access(
    root: HKEY,
    subkey: &str,
    access: windows::Win32::System::Registry::REG_SAM_FLAGS,
) -> Result<Option<RegKey>, ()> {
    let subkey = wide(subkey);
    let mut key = HKEY::default();
    // SAFETY: `subkey` is NUL-terminated UTF-16 and `key` is a valid out-pointer.
    let status = unsafe { RegOpenKeyExW(root, PCWSTR(subkey.as_ptr()), 0, access, &mut key) };
    if status.0 == 0 {
        Ok(Some(RegKey(key)))
    } else if status == ERROR_FILE_NOT_FOUND {
        Ok(None)
    } else {
        Err(())
    }
}

fn enum_subkeys(parent: HKEY) -> Vec<String> {
    let mut names = Vec::new();
    let mut index = 0u32;
    let mut buf = vec![0u16; 512];
    loop {
        let mut len = buf.len() as u32;
        // SAFETY: `parent` is a valid HKEY and `buf` has capacity `len` UTF-16 code units.
        let status = unsafe {
            RegEnumKeyExW(
                parent,
                index,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
                None,
                PWSTR::null(),
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status == ERROR_MORE_DATA {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if status.0 == 0 {
            names.push(String::from_utf16_lossy(&buf[..len as usize]));
            index += 1;
        } else {
            break;
        }
    }
    names
}

fn read_qword(key: HKEY, name: &str) -> Option<u64> {
    let name = wide(name);
    let mut value_type = REG_QWORD;
    let mut data = 0u64;
    let mut size = std::mem::size_of::<u64>() as u32;
    // SAFETY: `name` is NUL-terminated UTF-16 and `data` has size `size_of::<u64>()`.
    let status = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut value_type),
            Some((&mut data as *mut u64).cast()),
            Some(&mut size),
        )
    };
    (status.0 == 0 && value_type == REG_QWORD && size == std::mem::size_of::<u64>() as u32)
        .then_some(data)
}
