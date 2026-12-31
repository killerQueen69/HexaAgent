//! Cross-platform OS file-manager right-click Share / Send menu integration for LocalSend.
//!
//! - **macOS**: registers an `NSApplication` Services provider (`sendWithHexaLocalSend:userData:error:`)
//!   for Finder's right-click Services menu and syncs the embedded `HexaLocalSendShare.appex` Share
//!   Extension via `pluginkit` (which hands off via `hexa-agent://share?p=...`).
//! - **Windows**: registers per-user Explorer right-click menu entries (`HKCU\Software\Classes\*\shell`
//!   and `Directory\shell`) plus a `SendTo\Hexa LocalSend.lnk` shortcut (no admin required).
//! - **Linux**: installs per-user right-click actions for KDE Dolphin (`kio/servicemenus`),
//!   GNOME Files (`nautilus/scripts`), and Cinnamon Nemo (`nemo/actions`).

use anyhow::Result;
use std::path::Path;

pub(crate) const SHARE_URL_SCHEME: &str = "hexa-agent";
pub(crate) const SHARE_URL_HOST: &str = "share";

/// Extract local filesystem paths from incoming OS open-URL events (`hexa-agent://share?p=...`
/// or `file://...`).
pub(crate) fn extract_share_paths_from_urls(urls: &[url::Url]) -> Vec<String> {
    let mut out = Vec::new();
    for u in urls {
        if u.scheme().eq_ignore_ascii_case(SHARE_URL_SCHEME)
            && u.host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(SHARE_URL_HOST))
        {
            for (k, v) in u.query_pairs() {
                if k == "p" {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_owned());
                    }
                }
            }
        } else if u.scheme().eq_ignore_ascii_case("file")
            && let Ok(path) = u.to_file_path()
        {
            let s = path.to_string_lossy().into_owned();
            if !s.is_empty() {
                out.push(s);
            }
        }
    }
    out
}

#[cfg(target_os = "macos")]
pub(crate) use macos_impl::install_services_provider;

pub(crate) fn sync(
    enabled: bool,
    config_path: &Path,
    #[cfg(target_os = "linux")] desktop: bool,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let _ = config_path;
        macos_impl::sync(enabled)
    }
    #[cfg(windows)]
    {
        windows_impl::sync(enabled, config_path)
    }
    #[cfg(target_os = "linux")]
    {
        linux_impl::sync(enabled, config_path, desktop)
    }
}

pub(crate) fn unregister() {
    #[cfg(target_os = "macos")]
    macos_impl::unregister();
    #[cfg(windows)]
    windows_impl::unregister();
    #[cfg(target_os = "linux")]
    linux_impl::unregister();
}

// ---------------------------------------------------------------------------
// macOS: NSApplication servicesProvider + Share Extension pluginkit sync
// ---------------------------------------------------------------------------
#[cfg(target_os = "macos")]
mod macos_impl {
    use anyhow::Result;
    use objc2::{
        DeclaredClass, MainThreadOnly, define_class, msg_send,
        rc::Retained,
        runtime::{AnyObject, NSObject},
    };
    use objc2_app_kit::{NSApplication, NSPasteboard};
    use objc2_foundation::{MainThreadMarker, NSBundle, NSObjectProtocol, NSString};
    use std::{
        path::PathBuf,
        process::{Command, Stdio},
        sync::Arc,
    };

    const SHARE_EXTENSION_ID: &str = "com.hexatech.hexa-agent.share";

    struct ServicesIvars {
        on_share: Arc<dyn Fn(Vec<String>) + Send + Sync>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = ServicesIvars]
        struct HexaServicesProvider;

        unsafe impl NSObjectProtocol for HexaServicesProvider {}

        impl HexaServicesProvider {
            #[unsafe(method(sendWithHexaLocalSend:userData:error:))]
            fn send_with_hexa_localsend(
                &self,
                pasteboard: *mut NSPasteboard,
                _user_data: *mut NSString,
                _error: *mut *mut NSString,
            ) {
                // SAFETY: AppKit invokes this Services handler on the main thread with a valid pasteboard.
                let Some(pb) = (unsafe { pasteboard.as_ref() }) else {
                    return;
                };
                let paths = super::super::tray_drop::extract_pasteboard_file_paths(pb);
                if !paths.is_empty() {
                    (self.ivars().on_share)(paths);
                }
            }
        }
    );

    pub(crate) struct MacServicesGuard {
        _provider: Retained<HexaServicesProvider>,
    }

    impl Drop for MacServicesGuard {
        fn drop(&mut self) {
            if let Some(mtm) = MainThreadMarker::new() {
                let app = NSApplication::sharedApplication(mtm);
                let nil: *mut AnyObject = std::ptr::null_mut();
                // SAFETY: Detaches our services provider before deallocating `self._provider`.
                unsafe {
                    let _: () = msg_send![&*app, setServicesProvider: nil];
                }
            }
        }
    }

    pub(crate) fn install_services_provider(
        on_share: impl Fn(Vec<String>) + Send + Sync + 'static,
    ) -> Option<MacServicesGuard> {
        let mtm = MainThreadMarker::new()?;
        let alloc = mtm
            .alloc::<HexaServicesProvider>()
            .set_ivars(ServicesIvars {
                on_share: Arc::new(on_share),
            });
        // SAFETY: Standard `NSObject.init` on the main thread.
        let provider: Retained<HexaServicesProvider> = unsafe { msg_send![super(alloc), init] };
        let app = NSApplication::sharedApplication(mtm);
        // SAFETY: `app` and `provider` are valid AppKit/Foundation objects; `MacServicesGuard`
        // keeps `provider` alive and detaches it on drop.
        unsafe {
            let _: () = msg_send![&*app, setServicesProvider: &*provider];
        }
        Some(MacServicesGuard {
            _provider: provider,
        })
    }

    fn embedded_share_appex() -> Option<PathBuf> {
        let bundle = NSBundle::mainBundle();
        bundle.bundleIdentifier()?;
        let path = PathBuf::from(bundle.bundlePath().to_string())
            .join("Contents/PlugIns/HexaLocalSendShare.appex");
        path.is_dir().then_some(path)
    }

    pub(crate) fn sync(enabled: bool) -> Result<()> {
        let Some(appex) = embedded_share_appex() else {
            return Ok(());
        };
        std::thread::Builder::new()
            .name("share-ext-sync".into())
            .spawn(move || {
                if enabled {
                    let _ = Command::new("/usr/bin/pluginkit")
                        .arg("-a")
                        .arg(&appex)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    let _ = Command::new("/usr/bin/pluginkit")
                        .args(["-e", "use", "-i", SHARE_EXTENSION_ID])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                } else {
                    let _ = Command::new("/usr/bin/pluginkit")
                        .args(["-e", "ignore", "-i", SHARE_EXTENSION_ID])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            })?;
        Ok(())
    }

    pub(crate) fn unregister() {
        let _ = Command::new("/usr/bin/pluginkit")
            .args(["-e", "ignore", "-i", SHARE_EXTENSION_ID])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

// ---------------------------------------------------------------------------
// Windows: HKCU Explorer context menu (files & folders) + SendTo .lnk
// ---------------------------------------------------------------------------
#[cfg(windows)]
mod windows_impl {
    use super::super::notifications::{save_shortcut, shortcut_target};
    use crate::windows_com::take_co_os_string;
    use anyhow::{Context, Result};
    use std::{
        ffi::{OsStr, OsString},
        os::windows::ffi::OsStrExt,
        path::{Path, PathBuf},
    };
    use windows::{
        Win32::{
            Foundation::HANDLE,
            System::Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
                RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
            },
            UI::Shell::{FOLDERID_SendTo, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
        },
        core::PCWSTR,
    };

    const MENU_LABEL: &str = "Send with Hexa LocalSend";
    const SENDTO_LNK_NAME: &str = "Hexa LocalSend.lnk";
    const SHELL_KEYS: &[&str] = &[
        r"Software\Classes\*\shell\HexaLocalSend",
        r"Software\Classes\Directory\shell\HexaLocalSend",
    ];

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn set_reg_sz(subkey: &str, name: Option<&str>, value: &OsStr) -> Result<()> {
        let subkey_w = wide(OsStr::new(subkey));
        let mut key = HKEY::default();
        // SAFETY: `subkey_w` is NUL-terminated UTF-16 and `key` receives the opened handle.
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                0,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut key,
                None,
            )
        }
        .ok()
        .with_context(|| format!("Create registry key HKCU\\{subkey}"))?;

        let name_w = name.map(|n| wide(OsStr::new(n)));
        let name_ptr = match &name_w {
            Some(buf) => PCWSTR(buf.as_ptr()),
            None => PCWSTR::null(),
        };
        let value_w = wide(value);
        // SAFETY: `value_w` is a live NUL-terminated UTF-16 buffer aligned to `u16`.
        let bytes =
            unsafe { std::slice::from_raw_parts(value_w.as_ptr().cast::<u8>(), value_w.len() * 2) };
        // SAFETY: `key` is a valid opened handle and `bytes` is NUL-terminated UTF-16 for `REG_SZ`.
        let res = unsafe { RegSetValueExW(key, name_ptr, 0, REG_SZ, Some(bytes)) };
        // SAFETY: `key` is owned by this function.
        let _ = unsafe { RegCloseKey(key) };
        res.ok()
            .with_context(|| format!("Write registry value HKCU\\{subkey}"))?;
        Ok(())
    }

    fn delete_reg_tree(subkey: &str) {
        let subkey_w = wide(OsStr::new(subkey));
        // SAFETY: `subkey_w` is NUL-terminated UTF-16.
        let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(subkey_w.as_ptr())) };
    }

    fn sendto_shortcut_path() -> Result<PathBuf> {
        // SAFETY: `SHGetKnownFolderPath` returns a COM-allocated NUL-terminated UTF-16 path.
        let dir = unsafe {
            let folder = SHGetKnownFolderPath(&FOLDERID_SendTo, KF_FLAG_DEFAULT, HANDLE::default())
                .context("Locate Windows SendTo folder")?;
            PathBuf::from(take_co_os_string(folder))
        };
        Ok(dir.join(SENDTO_LNK_NAME))
    }

    pub(crate) fn sync(enabled: bool, config_path: &Path) -> Result<()> {
        if !enabled {
            unregister();
            return Ok(());
        }
        let exe = std::env::current_exe().context("Determine hexa-agent.exe path")?;
        let config = std::path::absolute(config_path)?;
        let ico = exe.with_file_name("hexa-agent.ico");
        let icon_value: OsString = if ico.is_file() {
            ico.into_os_string()
        } else {
            let mut s = exe.as_os_str().to_os_string();
            s.push(",0");
            s
        };

        let mut cmd = OsString::from("\"");
        cmd.push(exe.as_os_str());
        cmd.push("\" \"");
        cmd.push(config.as_os_str());
        cmd.push("\" --share \"%1\"");

        for &base in SHELL_KEYS {
            set_reg_sz(base, None, OsStr::new(MENU_LABEL))?;
            set_reg_sz(base, Some("Icon"), &icon_value)?;
            let cmd_key = format!(r"{base}\command");
            set_reg_sz(&cmd_key, None, &cmd)?;
        }

        let sendto = sendto_shortcut_path()?;
        let mut args = OsString::from("\"");
        args.push(config.as_os_str());
        args.push("\" --share");
        save_shortcut(&sendto, &exe, &args, config.parent(), false)?;
        Ok(())
    }

    pub(crate) fn unregister() {
        for &base in SHELL_KEYS {
            delete_reg_tree(base);
        }
        if let Ok(sendto) = sendto_shortcut_path()
            && let Ok(Some(target)) = shortcut_target(&sendto)
            && std::env::current_exe()
                .ok()
                .is_some_and(|exe| target.eq_ignore_ascii_case(&exe.to_string_lossy()))
        {
            let _ = std::fs::remove_file(sendto);
        }
    }
}

// ---------------------------------------------------------------------------
// Linux: KDE Dolphin servicemenu + GNOME Nautilus script + Cinnamon Nemo action
// ---------------------------------------------------------------------------
#[cfg(target_os = "linux")]
mod linux_impl {
    use anyhow::{Context, Result};
    use std::{
        env, fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
    };

    const MARKER: &str = "# Managed by HexaAgent";
    const KDE_REL: &str = "kio/servicemenus/hexa-localsend.desktop";
    const NAUTILUS_REL: &str = "nautilus/scripts/Send with Hexa LocalSend";
    const NEMO_REL: &str = "nemo/actions/hexa-localsend.nemo_action";

    fn flatpak_id() -> Option<String> {
        env::var("FLATPAK_ID").ok().filter(|id| !id.is_empty())
    }

    fn data_home() -> Result<PathBuf> {
        let base = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .map(|home| home.join(".local/share"))
            })
            .context("Set XDG_DATA_HOME or HOME to an absolute path")?;
        Ok(base)
    }

    fn sh_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    fn desktop_quote(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for ch in s.chars() {
            match ch {
                '"' | '\\' | '$' | '`' => {
                    out.push('\\');
                    out.push(ch);
                }
                _ => out.push(ch),
            }
        }
        out.push('"');
        out
    }

    fn command_prefix(config_path: &Path, desktop: bool) -> (String, String) {
        if let Some(id) = flatpak_id() {
            let desktop_cmd = format!("flatpak run {id} --desktop");
            let sh_cmd = format!("flatpak run {} --desktop", sh_quote(&id));
            return (desktop_cmd, sh_cmd);
        }
        if desktop {
            return ("hexa-agent --desktop".into(), "hexa-agent --desktop".into());
        }
        let exe = env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "hexa-agent".into());
        let cfg = std::path::absolute(config_path)
            .unwrap_or_else(|_| config_path.to_path_buf())
            .to_string_lossy()
            .into_owned();
        (
            format!("{} {}", desktop_quote(&exe), desktop_quote(&cfg)),
            format!("{} {}", sh_quote(&exe), sh_quote(&cfg)),
        )
    }

    pub(super) fn render_kde_menu(desktop_cmd: &str) -> String {
        format!(
            "{MARKER}\n\
             [Desktop Entry]\n\
             Type=Service\n\
             MimeType=all/all;\n\
             Actions=SendWithHexaLocalSend;\n\
             Icon=hexa-agent\n\
             X-KDE-Priority=TopLevel\n\
             \n\
             [Desktop Action SendWithHexaLocalSend]\n\
             Name=Send with Hexa LocalSend\n\
             Icon=hexa-agent\n\
             Exec={desktop_cmd} --share %F\n"
        )
    }

    pub(super) fn render_nautilus_script(sh_cmd: &str) -> String {
        format!(
            "#!/bin/sh\n\
             {MARKER}\n\
             set -f\n\
             if [ -n \"${{NAUTILUS_SCRIPT_SELECTED_FILE_PATHS:-}}\" ]; then\n\
               IFS='\n'\n\
               set -- $NAUTILUS_SCRIPT_SELECTED_FILE_PATHS\n\
             fi\n\
             exec {sh_cmd} --share \"$@\"\n"
        )
    }

    pub(super) fn render_nemo_action(desktop_cmd: &str) -> String {
        format!(
            "{MARKER}\n\
             [Nemo Action]\n\
             Name=Send with Hexa LocalSend\n\
             Comment=Send selected files or folders with Hexa LocalSend\n\
             Exec={desktop_cmd} --share %F\n\
             Icon-Name=hexa-agent\n\
             Selection=any\n\
             Extensions=any;\n\
             Quote=double\n"
        )
    }

    fn is_managed(path: &Path) -> bool {
        fs::read_to_string(path)
            .map(|c| c.lines().any(|l| l.trim() == MARKER))
            .unwrap_or(false)
    }

    fn write_managed(path: &Path, content: &str, mode: u32) -> Result<()> {
        if path.exists() && !is_managed(path) {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("Create {}", parent.display()))?;
        }
        crate::atomic_file::replace(path, content.as_bytes())
            .with_context(|| format!("Write {}", path.display()))?;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
        Ok(())
    }

    fn remove_managed(path: &Path) {
        if is_managed(path) {
            let _ = fs::remove_file(path);
        }
    }

    pub(crate) fn sync(enabled: bool, config_path: &Path, desktop: bool) -> Result<()> {
        if !enabled {
            unregister();
            return Ok(());
        }
        let root = data_home()?;
        let (desktop_cmd, sh_cmd) = command_prefix(config_path, desktop);
        write_managed(&root.join(KDE_REL), &render_kde_menu(&desktop_cmd), 0o755)?;
        write_managed(
            &root.join(NAUTILUS_REL),
            &render_nautilus_script(&sh_cmd),
            0o755,
        )?;
        write_managed(
            &root.join(NEMO_REL),
            &render_nemo_action(&desktop_cmd),
            0o644,
        )?;
        Ok(())
    }

    pub(crate) fn unregister() {
        let Ok(root) = data_home() else {
            return;
        };
        remove_managed(&root.join(KDE_REL));
        remove_managed(&root.join(NAUTILUS_REL));
        remove_managed(&root.join(NEMO_REL));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_share_url_and_file_url_paths() {
        let urls = vec![
            url::Url::parse(
                "hexa-agent://share?p=%2Ftmp%2Fa%20file.txt&p=%2Ftmp%2Fmy%20folder&ignored=1",
            )
            .unwrap(),
            url::Url::parse("hexa-agent://other?p=%2Fignored").unwrap(),
            url::Url::parse("https://example.com/?p=%2Fignored").unwrap(),
        ];
        assert_eq!(
            extract_share_paths_from_urls(&urls),
            vec!["/tmp/a file.txt", "/tmp/my folder"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn extracts_file_scheme_urls() {
        let urls = vec![url::Url::parse("file:///tmp/hello%20world.png").unwrap()];
        assert_eq!(
            extract_share_paths_from_urls(&urls),
            vec!["/tmp/hello world.png"]
        );
    }
}
