//! OS keychain storage for sensitive secrets (HA token, MQTT password).

#[cfg(not(test))]
const SERVICE: &str = "HexaAgent";

// ─── macOS ────────────────────────────────────────────────────────────────────

#[cfg(any(all(not(test), target_os = "macos"), test))]
mod macos_bundle {
    use std::collections::BTreeMap;

    pub(super) const BUNDLE_ACCOUNT: &str = "secrets";
    pub(super) const LEGACY_ACCOUNTS: [&str; 3] =
        ["home-assistant-token", "mqtt-password", "mpd-password"];

    pub(super) trait Backend {
        fn get_raw(&self, account: &str) -> anyhow::Result<Option<Vec<u8>>>;
        fn set_raw(&self, account: &str, bytes: &[u8]) -> anyhow::Result<bool>;
        fn delete_raw(&self, account: &str) -> anyhow::Result<()>;
    }

    enum LoadState {
        Unloaded,
        Loaded {
            entries: BTreeMap<String, String>,
            persisted: bool,
        },
        BundleLocked(String),
        PartialLegacy {
            entries: BTreeMap<String, String>,
            locked: BTreeMap<String, String>,
        },
    }

    pub(super) struct BundleCache {
        state: LoadState,
    }

    impl BundleCache {
        pub(super) const fn new() -> Self {
            Self {
                state: LoadState::Unloaded,
            }
        }

        fn load(&mut self, backend: &impl Backend) {
            match backend.get_raw(BUNDLE_ACCOUNT) {
                Ok(Some(bytes)) => match serde_json::from_slice::<BTreeMap<String, String>>(&bytes)
                {
                    Ok(entries) => {
                        self.state = LoadState::Loaded {
                            entries,
                            persisted: true,
                        };
                    }
                    Err(e) => {
                        self.state = LoadState::BundleLocked(format!(
                            "keychain bundle is invalid JSON: {e}"
                        ));
                    }
                },
                Err(e) => {
                    self.state = LoadState::BundleLocked(e.to_string());
                }
                Ok(None) => {
                    // One-time migration from legacy per-account items into a single bundle item
                    // so macOS only maintains one ACL and prompts at most once per new signature.
                    let mut entries = BTreeMap::new();
                    let mut locked = BTreeMap::new();
                    for legacy in LEGACY_ACCOUNTS {
                        match backend.get_raw(legacy) {
                            Ok(Some(bytes)) => match String::from_utf8(bytes) {
                                Ok(value) if !value.is_empty() => {
                                    entries.insert(legacy.to_owned(), value);
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    locked.insert(
                                        legacy.to_owned(),
                                        format!("keychain value is not UTF-8: {e}"),
                                    );
                                }
                            },
                            Ok(None) => {}
                            Err(e) => {
                                locked.insert(legacy.to_owned(), e.to_string());
                            }
                        }
                    }
                    if !locked.is_empty() {
                        self.state = LoadState::PartialLegacy { entries, locked };
                        return;
                    }
                    let persisted = if entries.is_empty() {
                        false
                    } else {
                        serde_json::to_vec(&entries)
                            .ok()
                            .and_then(|json| backend.set_raw(BUNDLE_ACCOUNT, &json).ok())
                            .unwrap_or(false)
                    };
                    self.state = LoadState::Loaded { entries, persisted };
                }
            }
        }

        pub(super) fn get(
            &mut self,
            backend: &impl Backend,
            account: &str,
        ) -> anyhow::Result<Option<String>> {
            if matches!(self.state, LoadState::Unloaded) {
                self.load(backend);
            }
            match &self.state {
                LoadState::Loaded { entries, .. } => {
                    Ok(entries.get(account).filter(|s| !s.is_empty()).cloned())
                }
                LoadState::BundleLocked(err) => Err(anyhow::anyhow!("{err}")),
                LoadState::PartialLegacy { entries, locked } => {
                    if let Some(err) = locked.get(account) {
                        Err(anyhow::anyhow!("{err}"))
                    } else {
                        Ok(entries.get(account).filter(|s| !s.is_empty()).cloned())
                    }
                }
                LoadState::Unloaded => unreachable!(),
            }
        }

        pub(super) fn set(
            &mut self,
            backend: &impl Backend,
            account: &str,
            secret: &str,
        ) -> anyhow::Result<bool> {
            if !matches!(self.state, LoadState::Loaded { .. }) {
                self.load(backend);
            }
            if let LoadState::PartialLegacy { entries, locked } = &mut self.state
                && locked.len() == 1
                && locked.contains_key(account)
            {
                let entries = std::mem::take(entries);
                self.state = LoadState::Loaded {
                    entries,
                    persisted: false,
                };
            }
            match &mut self.state {
                LoadState::Loaded { entries, persisted } => {
                    let mut next = entries.clone();
                    next.insert(account.to_owned(), secret.to_owned());
                    let json = serde_json::to_vec(&next)?;
                    if backend.set_raw(BUNDLE_ACCOUNT, &json)? {
                        *entries = next;
                        *persisted = true;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                }
                LoadState::BundleLocked(err) => Err(anyhow::anyhow!("{err}")),
                LoadState::PartialLegacy { locked, .. } => {
                    let err = locked
                        .values()
                        .next()
                        .cloned()
                        .unwrap_or_else(|| "keychain locked".into());
                    Err(anyhow::anyhow!("{err}"))
                }
                LoadState::Unloaded => unreachable!(),
            }
        }

        pub(super) fn delete(
            &mut self,
            backend: &impl Backend,
            account: &str,
        ) -> anyhow::Result<()> {
            if matches!(self.state, LoadState::Unloaded) {
                self.load(backend);
            }
            match &mut self.state {
                LoadState::Loaded { entries, persisted } => {
                    if !entries.contains_key(account) {
                        return Ok(());
                    }
                    let mut next = entries.clone();
                    next.remove(account);
                    if next.is_empty() {
                        if *persisted {
                            backend.delete_raw(BUNDLE_ACCOUNT)?;
                        }
                        *entries = next;
                        *persisted = false;
                    } else {
                        let json = serde_json::to_vec(&next)?;
                        if backend.set_raw(BUNDLE_ACCOUNT, &json)? {
                            *persisted = true;
                        }
                        *entries = next;
                    }
                    Ok(())
                }
                LoadState::BundleLocked(_) | LoadState::PartialLegacy { .. } => Ok(()),
                LoadState::Unloaded => unreachable!(),
            }
        }
    }
}

#[cfg(all(not(test), target_os = "macos"))]
struct MacOsKeychainBackend;

#[cfg(all(not(test), target_os = "macos"))]
impl macos_bundle::Backend for MacOsKeychainBackend {
    fn get_raw(&self, account: &str) -> anyhow::Result<Option<Vec<u8>>> {
        use security_framework::passwords::get_generic_password;
        match get_generic_password(SERVICE, account) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.code() == -25300 => Ok(None),
            Err(e) => Err(anyhow::anyhow!("keychain get error: {e}")),
        }
    }

    fn set_raw(&self, account: &str, bytes: &[u8]) -> anyhow::Result<bool> {
        use security_framework::passwords::{delete_generic_password, set_generic_password};
        // Update in place via SecItemAdd/SecItemUpdate to preserve the item ACL.
        // Only recreate if macOS refuses an owner edit (-25244).
        match set_generic_password(SERVICE, account, bytes) {
            Ok(()) => Ok(true),
            Err(e) if e.code() == -25244 => {
                let _ = delete_generic_password(SERVICE, account);
                match set_generic_password(SERVICE, account, bytes) {
                    Ok(()) => Ok(true),
                    Err(e) if matches!(e.code(), -25294 | -25295 | -25308) => Ok(false),
                    Err(e) => Err(anyhow::anyhow!("keychain set error: {e}")),
                }
            }
            Err(e) if matches!(e.code(), -25294 | -25295 | -25308) => Ok(false),
            Err(e) => Err(anyhow::anyhow!("keychain set error: {e}")),
        }
    }

    fn delete_raw(&self, account: &str) -> anyhow::Result<()> {
        use security_framework::passwords::delete_generic_password;
        match delete_generic_password(SERVICE, account) {
            Ok(()) => Ok(()),
            Err(e) if matches!(e.code(), -25300 | -25294 | -25295 | -25308) => Ok(()),
            Err(e) => Err(anyhow::anyhow!("keychain delete error: {e}")),
        }
    }
}

#[cfg(all(not(test), target_os = "macos"))]
fn macos_cache() -> &'static std::sync::Mutex<macos_bundle::BundleCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<macos_bundle::BundleCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(macos_bundle::BundleCache::new()))
}

#[cfg(all(not(test), target_os = "macos"))]
pub fn set(account: &str, secret: &str) -> anyhow::Result<bool> {
    let mut cache = macos_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.set(&MacOsKeychainBackend, account, secret)
}

#[cfg(all(not(test), target_os = "macos"))]
pub fn get(account: &str) -> anyhow::Result<Option<String>> {
    let mut cache = macos_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.get(&MacOsKeychainBackend, account)
}

#[cfg(all(not(test), target_os = "macos"))]
pub fn delete(account: &str) -> anyhow::Result<()> {
    let mut cache = macos_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.delete(&MacOsKeychainBackend, account)
}

// ─── Windows ──────────────────────────────────────────────────────────────────

#[cfg(all(not(test), windows))]
pub fn set(account: &str, secret: &str) -> anyhow::Result<bool> {
    use windows::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredWriteW,
    };
    use windows::core::PWSTR;

    let mut target = encode_wide(&format!("{SERVICE}/{account}"));
    let mut username = encode_wide(account);
    let credential_blob = secret.as_bytes();
    let blob_len = u32::try_from(credential_blob.len())
        .map_err(|_| anyhow::anyhow!("credential exceeds maximum size"))?;

    let cred = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_mut_ptr()),
        UserName: PWSTR(username.as_mut_ptr()),
        CredentialBlobSize: blob_len,
        CredentialBlob: credential_blob.as_ptr().cast_mut(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    // SAFETY: `cred` points to NUL-terminated `target`/`user` and `secret` bytes valid for this call.
    unsafe { CredWriteW(&cred, 0) }.map_err(|e| anyhow::anyhow!("CredWriteW: {e}"))?;
    Ok(true)
}

#[cfg(all(not(test), windows))]
pub fn get(account: &str) -> anyhow::Result<Option<String>> {
    use windows::Win32::Security::Credentials::{
        CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW,
    };
    use windows::core::PCWSTR;

    let target = encode_wide(&format!("{SERVICE}/{account}"));
    // SAFETY: `target` is NUL-terminated UTF-16; `pcred` is allocated by `CredReadW` and freed by `CredFree`.
    unsafe {
        let mut pcred: *mut CREDENTIALW = std::ptr::null_mut();
        match CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, 0, &mut pcred) {
            Ok(()) => {
                let cred = &*pcred;
                let secret = if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
                    Ok(String::new())
                } else {
                    let blob = std::slice::from_raw_parts(
                        cred.CredentialBlob,
                        cred.CredentialBlobSize as usize,
                    );
                    String::from_utf8(blob.to_vec())
                        .map_err(|e| anyhow::anyhow!("credential blob is not UTF-8: {e}"))
                };
                CredFree(pcred.cast());
                let s = secret?;
                Ok(if s.is_empty() { None } else { Some(s) })
            }
            Err(e) if matches!(e.code().0 as u32, 0x80070490 | 0x80070002) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("CredReadW: {e}")),
        }
    }
}

#[cfg(all(not(test), windows))]
pub fn delete(account: &str) -> anyhow::Result<()> {
    use windows::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CredDeleteW};
    use windows::core::PCWSTR;

    let target = encode_wide(&format!("{SERVICE}/{account}"));
    // SAFETY: `target` is NUL-terminated UTF-16 for `CredDeleteW`.
    unsafe {
        match CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, 0) {
            Ok(()) => Ok(()),
            Err(e) if matches!(e.code().0 as u32, 0x80070490 | 0x80070002) => Ok(()),
            Err(e) => Err(anyhow::anyhow!("CredDeleteW: {e}")),
        }
    }
}

#[cfg(all(not(test), windows))]
fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ─── Linux ────────────────────────────────────────────────────────────────────

#[cfg(all(not(test), target_os = "linux"))]
pub fn set(account: &str, secret: &str) -> anyhow::Result<bool> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = match Command::new("secret-tool")
        .args([
            "store",
            &format!("--label=HexaAgent {account}"),
            "service",
            SERVICE,
            "account",
            account,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return Ok(false),
    };
    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(secret.as_bytes()).is_err()
    {
        let _ = child.wait();
        return Ok(false);
    }
    Ok(child.wait().is_ok_and(|status| status.success()))
}

#[cfg(all(not(test), target_os = "linux"))]
pub fn get(account: &str) -> anyhow::Result<Option<String>> {
    use std::process::Command;

    let output = Command::new("secret-tool")
        .args(["lookup", "service", SERVICE, "account", account])
        .output()
        .map_err(|e| anyhow::anyhow!("secret-tool unavailable: {e}"))?;
    if !output.status.success() {
        if output.stdout.is_empty() && output.stderr.is_empty() {
            return Ok(None);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::anyhow!(
            "secret-tool lookup failed: {}",
            stderr.trim()
        ));
    }
    if output.stdout.is_empty() {
        return Ok(None);
    }
    let s = String::from_utf8(output.stdout)
        .map_err(|e| anyhow::anyhow!("secret-tool output is not UTF-8: {e}"))?;
    let s = s.trim_end_matches('\n').to_string();
    Ok(if s.is_empty() { None } else { Some(s) })
}

#[cfg(all(not(test), target_os = "linux"))]
pub fn delete(account: &str) -> anyhow::Result<()> {
    use std::process::{Command, Stdio};

    let _ = Command::new("secret-tool")
        .args(["clear", "service", SERVICE, "account", account])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Ok(())
}

// ─── Fallback (unsupported platform) ─────────────────────────────────────────

#[cfg(all(not(test), not(any(target_os = "macos", windows, target_os = "linux"))))]
pub fn set(_account: &str, _secret: &str) -> anyhow::Result<bool> {
    Ok(false)
}

#[cfg(all(not(test), not(any(target_os = "macos", windows, target_os = "linux"))))]
pub fn get(_account: &str) -> anyhow::Result<Option<String>> {
    Ok(None)
}

#[cfg(all(not(test), not(any(target_os = "macos", windows, target_os = "linux"))))]
pub fn delete(_account: &str) -> anyhow::Result<()> {
    Ok(())
}

// ─── Test double (isolated per test thread) ───────────────────────────────────

#[cfg(test)]
thread_local! {
    static TEST_STORE: std::cell::RefCell<std::collections::HashMap<String, String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    static TEST_GET_LOCKED: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

#[cfg(test)]
pub(crate) fn set_test_get_locked(account: &str, locked: bool) {
    TEST_GET_LOCKED.with(|set| {
        let mut set = set.borrow_mut();
        if locked {
            set.insert(account.to_owned());
        } else {
            set.remove(account);
        }
    });
}

#[cfg(test)]
pub fn set(account: &str, secret: &str) -> anyhow::Result<bool> {
    TEST_STORE.with(|store| {
        store
            .borrow_mut()
            .insert(account.to_owned(), secret.to_owned());
    });
    Ok(true)
}

#[cfg(test)]
pub fn get(account: &str) -> anyhow::Result<Option<String>> {
    if TEST_GET_LOCKED.with(|set| set.borrow().contains(account)) {
        return Err(anyhow::anyhow!("keychain locked for test"));
    }
    Ok(TEST_STORE.with(|store| {
        store
            .borrow()
            .get(account)
            .filter(|s| !s.is_empty())
            .cloned()
    }))
}

#[cfg(test)]
pub fn delete(account: &str) -> anyhow::Result<()> {
    TEST_STORE.with(|store| {
        store.borrow_mut().remove(account);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::macos_bundle::{BUNDLE_ACCOUNT, Backend, BundleCache};
    use super::*;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashSet};

    #[derive(Default)]
    struct MockBackend {
        items: RefCell<BTreeMap<String, Vec<u8>>>,
        locked: RefCell<HashSet<String>>,
        get_calls: RefCell<Vec<String>>,
        set_calls: RefCell<Vec<String>>,
        delete_calls: RefCell<Vec<String>>,
    }

    impl MockBackend {
        fn insert(&self, account: &str, value: &[u8]) {
            self.items
                .borrow_mut()
                .insert(account.to_owned(), value.to_vec());
        }

        fn set_locked(&self, account: &str, locked: bool) {
            let mut set = self.locked.borrow_mut();
            if locked {
                set.insert(account.to_owned());
            } else {
                set.remove(account);
            }
        }
    }

    impl Backend for MockBackend {
        fn get_raw(&self, account: &str) -> anyhow::Result<Option<Vec<u8>>> {
            self.get_calls.borrow_mut().push(account.to_owned());
            if self.locked.borrow().contains(account) {
                return Err(anyhow::anyhow!("keychain locked for {account}"));
            }
            Ok(self.items.borrow().get(account).cloned())
        }

        fn set_raw(&self, account: &str, bytes: &[u8]) -> anyhow::Result<bool> {
            self.set_calls.borrow_mut().push(account.to_owned());
            self.items
                .borrow_mut()
                .insert(account.to_owned(), bytes.to_vec());
            Ok(true)
        }

        fn delete_raw(&self, account: &str) -> anyhow::Result<()> {
            self.delete_calls.borrow_mut().push(account.to_owned());
            self.items.borrow_mut().remove(account);
            Ok(())
        }
    }

    #[test]
    fn set_get_overwrite_and_delete_roundtrip() -> anyhow::Result<()> {
        assert_eq!(get("unit-test-account")?, None);
        assert!(set("unit-test-account", "first-secret")?);
        assert_eq!(get("unit-test-account")?.as_deref(), Some("first-secret"));
        assert!(set("unit-test-account", "second-secret")?);
        assert_eq!(get("unit-test-account")?.as_deref(), Some("second-secret"));
        delete("unit-test-account")?;
        assert_eq!(get("unit-test-account")?, None);
        delete("unit-test-account")?;
        Ok(())
    }

    #[test]
    fn bundle_reads_keychain_only_once_across_all_accounts() -> anyhow::Result<()> {
        let backend = MockBackend::default();
        backend.insert(
            BUNDLE_ACCOUNT,
            br#"{"home-assistant-token":"ha-tok","mqtt-password":"mqtt-pw","mpd-password":"mpd-pw"}"#,
        );
        let mut cache = BundleCache::new();

        for _ in 0..3 {
            assert_eq!(
                cache.get(&backend, "home-assistant-token")?.as_deref(),
                Some("ha-tok")
            );
            assert_eq!(
                cache.get(&backend, "mqtt-password")?.as_deref(),
                Some("mqtt-pw")
            );
            assert_eq!(
                cache.get(&backend, "mpd-password")?.as_deref(),
                Some("mpd-pw")
            );
        }
        assert_eq!(backend.get_calls.borrow().as_slice(), &[BUNDLE_ACCOUNT]);
        Ok(())
    }

    #[test]
    fn bundle_migrates_legacy_items_without_deleting_them() -> anyhow::Result<()> {
        let backend = MockBackend::default();
        backend.insert("home-assistant-token", b"ha-tok");
        backend.insert("mqtt-password", b"mqtt-pw");
        let mut cache = BundleCache::new();

        assert_eq!(
            cache.get(&backend, "home-assistant-token")?.as_deref(),
            Some("ha-tok")
        );
        assert_eq!(
            cache.get(&backend, "mqtt-password")?.as_deref(),
            Some("mqtt-pw")
        );
        assert_eq!(cache.get(&backend, "mpd-password")?, None);
        assert_eq!(backend.set_calls.borrow().as_slice(), &[BUNDLE_ACCOUNT]);
        assert!(backend.delete_calls.borrow().is_empty());

        // A fresh process reads only the consolidated bundle item.
        backend.get_calls.borrow_mut().clear();
        let mut next_launch = BundleCache::new();
        assert_eq!(
            next_launch.get(&backend, "mqtt-password")?.as_deref(),
            Some("mqtt-pw")
        );
        assert_eq!(
            next_launch
                .get(&backend, "home-assistant-token")?
                .as_deref(),
            Some("ha-tok")
        );
        assert_eq!(backend.get_calls.borrow().as_slice(), &[BUNDLE_ACCOUNT]);
        Ok(())
    }

    #[test]
    fn locked_bundle_does_not_reprompt_or_clobber_sibling_secrets() -> anyhow::Result<()> {
        let backend = MockBackend::default();
        backend.insert(
            BUNDLE_ACCOUNT,
            br#"{"home-assistant-token":"ha-tok","mqtt-password":"mqtt-pw"}"#,
        );
        backend.set_locked(BUNDLE_ACCOUNT, true);
        let mut cache = BundleCache::new();

        assert!(cache.get(&backend, "home-assistant-token").is_err());
        assert!(cache.get(&backend, "mqtt-password").is_err());
        assert!(cache.get(&backend, "mpd-password").is_err());
        assert_eq!(backend.get_calls.borrow().as_slice(), &[BUNDLE_ACCOUNT]);

        // Writing while still locked fails rather than wiping sibling keys.
        assert!(cache.set(&backend, "mqtt-password", "new-pw").is_err());
        assert!(backend.set_calls.borrow().is_empty());

        // Once unlocked, set reloads sibling secrets and preserves them.
        backend.set_locked(BUNDLE_ACCOUNT, false);
        assert!(cache.set(&backend, "mqtt-password", "new-pw")?);
        assert_eq!(
            cache.get(&backend, "home-assistant-token")?.as_deref(),
            Some("ha-tok")
        );
        assert_eq!(
            cache.get(&backend, "mqtt-password")?.as_deref(),
            Some("new-pw")
        );
        Ok(())
    }

    #[test]
    fn partial_legacy_lock_preserves_unreadable_secret() -> anyhow::Result<()> {
        let backend = MockBackend::default();
        backend.insert("home-assistant-token", b"ha-tok");
        backend.insert("mqtt-password", b"mqtt-pw");
        backend.set_locked("mqtt-password", true);
        let mut cache = BundleCache::new();

        assert_eq!(
            cache.get(&backend, "home-assistant-token")?.as_deref(),
            Some("ha-tok")
        );
        assert!(cache.get(&backend, "mqtt-password").is_err());
        assert!(backend.set_calls.borrow().is_empty());
        assert!(!backend.items.borrow().contains_key(BUNDLE_ACCOUNT));
        Ok(())
    }

    #[test]
    fn delete_updates_bundle_and_removes_when_empty() -> anyhow::Result<()> {
        let backend = MockBackend::default();
        let mut cache = BundleCache::new();

        assert!(cache.set(&backend, "home-assistant-token", "ha-tok")?);
        assert!(cache.set(&backend, "mqtt-password", "mqtt-pw")?);
        cache.delete(&backend, "mqtt-password")?;
        assert_eq!(cache.get(&backend, "mqtt-password")?, None);
        assert_eq!(
            cache.get(&backend, "home-assistant-token")?.as_deref(),
            Some("ha-tok")
        );
        assert!(backend.delete_calls.borrow().is_empty());

        cache.delete(&backend, "home-assistant-token")?;
        assert_eq!(cache.get(&backend, "home-assistant-token")?, None);
        assert_eq!(backend.delete_calls.borrow().as_slice(), &[BUNDLE_ACCOUNT]);
        Ok(())
    }
}
