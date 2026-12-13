use super::{
    super::mic_icon, LocalAction, LocalNotification, MAX_STACKED_NOTIFICATIONS, NotificationStack,
};
use crate::{
    agent::{InboundNotification, NotificationActionEvent},
    logging::log,
    windows_com::{ComGuard, take_co_os_string},
};
use anyhow::{Context, Result};
use std::{
    cell::{Cell, RefCell},
    ffi::{OsStr, OsString},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use windows::{
    Data::Xml::Dom::XmlDocument,
    Foundation::{IPropertyValue, TypedEventHandler},
    UI::Notifications::{
        NotificationSetting, ToastActivatedEventArgs, ToastDismissalReason,
        ToastDismissedEventArgs, ToastNotification, ToastNotificationManager, ToastNotifier,
    },
    Win32::{
        Foundation::{HANDLE, HWND},
        Storage::EnhancedStorage::{PKEY_AppUserModel_ID, PKEY_AppUserModel_ToastActivatorCLSID},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, IPersistFile,
                STGM_READ,
                StructuredStorage::{
                    InitPropVariantFromCLSID, PVCHF_DEFAULT, PropVariantChangeType,
                },
            },
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_READ, REG_BINARY, RegCloseKey, RegOpenKeyExW,
                RegQueryValueExW,
            },
            Variant::VT_LPWSTR,
            WinRT::{RO_INIT_SINGLETHREADED, RoInitialize, RoUninitialize},
        },
        UI::Shell::{
            FOLDERID_Programs, FOLDERID_Startup, IShellLinkW, KF_FLAG_DEFAULT,
            PropertiesSystem::IPropertyStore, SHGetKnownFolderPath, ShellExecuteW, ShellLink,
        },
        UI::WindowsAndMessaging::SW_SHOWNORMAL,
    },
    core::{GUID, HSTRING, IInspectable, Interface, PCWSTR, PROPVARIANT, w},
};

type ActionCallback = Arc<dyn Fn(NotificationActionEvent) + Send + Sync>;
type LocalActionCallback = Arc<dyn Fn(LocalAction) + Send + Sync>;

const APP_ID: &str = "com.hexatech.hexa-agent";
const LOCAL_GROUP: &str = "hexa-local";
const INBOUND_GROUP: &str = "ha-inbound";
// The shell uses this stub activator to retain protocol toasts in Notification Center.
const TOAST_ACTIVATOR: GUID = GUID::from_u128(0x16fc26d0_3f50_4102_a7b3_ada2a6998064);

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Dropped on the UI thread after successful initialization there.
        unsafe { RoUninitialize() };
    }
}

pub struct Notifications {
    notifier: ToastNotifier,
    config: PathBuf,
    action_handler: Arc<Mutex<Option<ActionCallback>>>,
    local_action_handler: Arc<Mutex<Option<LocalActionCallback>>>,
    stacked: RefCell<NotificationStack<(&'static str, String)>>,
    next_stack_id: Cell<u32>,
    _apartment: Apartment,
}

impl Notifications {
    pub fn new(path: &Path) -> Result<Self> {
        // SAFETY: Called on the UI thread, which uses a single-threaded apartment.
        unsafe { RoInitialize(RO_INIT_SINGLETHREADED)? };
        let apartment = Apartment;
        register_shortcut(path).context("Register Start menu notification identity")?;
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?;
        Ok(Self {
            notifier,
            config: path.into(),
            action_handler: Arc::new(Mutex::new(None)),
            local_action_handler: Arc::new(Mutex::new(None)),
            stacked: RefCell::new(NotificationStack::new(MAX_STACKED_NOTIFICATIONS)),
            next_stack_id: Cell::new(0),
            _apartment: apartment,
        })
    }

    fn track_stacked(&self, group: &'static str, tag: &str) {
        if let Some((old_group, old_tag)) = self.stacked.borrow_mut().push((group, tag.to_owned()))
            && let Ok(history) = ToastNotificationManager::History()
        {
            let _ = history.RemoveGroupedTagWithId(
                &HSTRING::from(old_tag.as_str()),
                &HSTRING::from(old_group),
                &HSTRING::from(APP_ID),
            );
        }
    }

    pub fn set_action_handler(&self, handler: ActionCallback) {
        if let Ok(mut guard) = self.action_handler.lock() {
            *guard = Some(handler);
        }
    }

    pub fn set_local_action_handler(&self, handler: LocalActionCallback) {
        if let Ok(mut guard) = self.local_action_handler.lock() {
            *guard = Some(handler);
        }
    }

    pub fn show_local(&self, notification: &LocalNotification) -> Result<()> {
        let icon = mic_icon::notification_png(&self.config, notification.icon).and_then(|path| {
            url::Url::from_file_path(&path).map_err(|()| {
                anyhow::anyhow!("Invalid notification image path: {}", path.display())
            })
        });
        let xml = XmlDocument::new()?;
        xml.LoadXml(&HSTRING::from(
            r#"<toast><visual><binding template="ToastGeneric"/></visual></toast>"#,
        ))?;
        let binding = xml.SelectSingleNode(&HSTRING::from("//binding"))?;
        if notification.title != "HexaAgent" {
            let title_el = xml.CreateElement(&HSTRING::from("text"))?;
            title_el.SetInnerText(&HSTRING::from(notification.title))?;
            binding.AppendChild(&title_el)?;
        }
        let body_el = xml.CreateElement(&HSTRING::from("text"))?;
        body_el.SetInnerText(&HSTRING::from(&notification.message))?;
        binding.AppendChild(&body_el)?;
        match icon {
            Ok(icon) => {
                let image = xml.CreateElement(&HSTRING::from("image"))?;
                image.SetAttribute(
                    &HSTRING::from("placement"),
                    &HSTRING::from("appLogoOverride"),
                )?;
                image.SetAttribute(&HSTRING::from("src"), &HSTRING::from(icon.as_str()))?;
                binding.AppendChild(&image)?;
            }
            Err(error) => log(
                &self.config,
                &format!("Notification icon failed: {error:#}"),
            ),
        }
        let toast_node = xml.SelectSingleNode(&HSTRING::from("//toast"))?;
        if !notification.sound {
            let audio_el = xml.CreateElement(&HSTRING::from("audio"))?;
            audio_el.SetAttribute(&HSTRING::from("silent"), &HSTRING::from("true"))?;
            toast_node.AppendChild(&audio_el)?;
        }
        if let Some(button) = notification.action {
            let actions_el = xml.CreateElement(&HSTRING::from("actions"))?;
            let action_el = xml.CreateElement(&HSTRING::from("action"))?;
            action_el.SetAttribute(&HSTRING::from("content"), &HSTRING::from(button.title))?;
            action_el.SetAttribute(
                &HSTRING::from("arguments"),
                &HSTRING::from(button.action.id()),
            )?;
            action_el.SetAttribute(
                &HSTRING::from("activationType"),
                &HSTRING::from("foreground"),
            )?;
            actions_el.AppendChild(&action_el)?;
            toast_node.AppendChild(&actions_el)?;
        }

        let toast = ToastNotification::CreateToastNotification(&xml)?;
        toast.SetGroup(&HSTRING::from(LOCAL_GROUP))?;
        match notification.replace_tag {
            Some(tag) => {
                toast.SetTag(&HSTRING::from(tag))?;
            }
            None => {
                let seq = self.next_stack_id.get().wrapping_add(1);
                self.next_stack_id.set(seq);
                let tag = format!("s{seq:x}");
                toast.SetTag(&HSTRING::from(&tag))?;
                self.track_stacked(LOCAL_GROUP, &tag);
            }
        }

        if notification.action.is_some() {
            let handler_ref = Arc::clone(&self.local_action_handler);
            let activated =
                TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, args| {
                    if let Some(inspectable) = args
                        && let Ok(event_args) = inspectable.cast::<ToastActivatedEventArgs>()
                        && let Ok(raw_args) = event_args.Arguments()
                        && let Some(action) = LocalAction::from_id(&raw_args.to_string())
                    {
                        let cb = handler_ref.lock().ok().and_then(|guard| guard.clone());
                        if let Some(cb) = cb {
                            cb(action);
                        }
                    }
                    Ok(())
                });
            let _ = toast.Activated(&activated);
        }

        self.notifier.Show(&toast)?;
        Ok(())
    }

    pub fn show_inbound(&self, notification: &InboundNotification) -> Result<()> {
        let xml = XmlDocument::new()?;
        xml.LoadXml(&HSTRING::from(
            r#"<toast><visual><binding template="ToastGeneric"/></visual></toast>"#,
        ))?;
        let binding = xml.SelectSingleNode(&HSTRING::from("//binding"))?;
        let title_el = xml.CreateElement(&HSTRING::from("text"))?;
        title_el.SetInnerText(&HSTRING::from(&notification.title))?;
        binding.AppendChild(&title_el)?;

        if !notification.message.is_empty() {
            let body_el = xml.CreateElement(&HSTRING::from("text"))?;
            body_el.SetInnerText(&HSTRING::from(&notification.message))?;
            binding.AppendChild(&body_el)?;
        }
        if let Some(subtitle) = &notification.subtitle {
            let attr_el = xml.CreateElement(&HSTRING::from("text"))?;
            attr_el.SetAttribute(&HSTRING::from("placement"), &HSTRING::from("attribution"))?;
            attr_el.SetInnerText(&HSTRING::from(subtitle))?;
            binding.AppendChild(&attr_el)?;
        }
        if let Some(path) = &notification.image_path
            && let Ok(url) = url::Url::from_file_path(path)
        {
            let image_el = xml.CreateElement(&HSTRING::from("image"))?;
            image_el.SetAttribute(&HSTRING::from("placement"), &HSTRING::from("hero"))?;
            image_el.SetAttribute(&HSTRING::from("src"), &HSTRING::from(url.as_str()))?;
            binding.AppendChild(&image_el)?;
        }
        let toast_node = xml.SelectSingleNode(&HSTRING::from("//toast"))?;
        if !notification.sound {
            let audio_el = xml.CreateElement(&HSTRING::from("audio"))?;
            audio_el.SetAttribute(&HSTRING::from("silent"), &HSTRING::from("true"))?;
            toast_node.AppendChild(&audio_el)?;
        }
        if !notification.actions.is_empty() {
            let actions_el = xml.CreateElement(&HSTRING::from("actions"))?;
            if let Some(reply_btn) = notification.actions.iter().find(|b| b.reply) {
                let input_el = xml.CreateElement(&HSTRING::from("input"))?;
                input_el.SetAttribute(&HSTRING::from("id"), &HSTRING::from("reply"))?;
                input_el.SetAttribute(&HSTRING::from("type"), &HSTRING::from("text"))?;
                let placeholder = reply_btn
                    .placeholder
                    .as_deref()
                    .unwrap_or("Type a reply...");
                input_el.SetAttribute(
                    &HSTRING::from("placeHolderContent"),
                    &HSTRING::from(placeholder),
                )?;
                actions_el.AppendChild(&input_el)?;
            }
            for button in &notification.actions {
                let action_el = xml.CreateElement(&HSTRING::from("action"))?;
                action_el.SetAttribute(&HSTRING::from("content"), &HSTRING::from(&button.title))?;
                action_el.SetAttribute(&HSTRING::from("arguments"), &HSTRING::from(&button.id))?;
                action_el.SetAttribute(
                    &HSTRING::from("activationType"),
                    &HSTRING::from("foreground"),
                )?;
                if button.reply {
                    action_el
                        .SetAttribute(&HSTRING::from("hint-inputId"), &HSTRING::from("reply"))?;
                }
                actions_el.AppendChild(&action_el)?;
            }
            toast_node.AppendChild(&actions_el)?;
        }

        let toast = ToastNotification::CreateToastNotification(&xml)?;
        toast.SetGroup(&HSTRING::from(INBOUND_GROUP))?;
        let tag: String = notification.id.chars().take(16).collect();
        if !tag.is_empty() {
            toast.SetTag(&HSTRING::from(&tag))?;
            self.track_stacked(INBOUND_GROUP, &tag);
        }

        let notif_id = notification.id.clone();
        let handler_ref = Arc::clone(&self.action_handler);
        let activated =
            TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, args| {
                let mut action_id = Some("default".to_owned());
                let mut reply = None;
                if let Some(inspectable) = args
                    && let Ok(event_args) = inspectable.cast::<ToastActivatedEventArgs>()
                {
                    if let Ok(raw_args) = event_args.Arguments() {
                        let text = raw_args.to_string();
                        if !text.is_empty() {
                            action_id = Some(text);
                        }
                    }
                    if let Ok(input) = event_args.UserInput()
                        && let Ok(val) = input.Lookup(&HSTRING::from("reply"))
                        && let Ok(prop) = val.cast::<IPropertyValue>()
                        && let Ok(text) = prop.GetString()
                    {
                        let s = text.to_string();
                        if !s.is_empty() {
                            reply = Some(s);
                        }
                    }
                }
                let event = NotificationActionEvent {
                    event_type: if reply.is_some() { "reply" } else { "action" },
                    notification_id: notif_id.clone(),
                    action_id,
                    reply,
                };
                let cb = handler_ref.lock().ok().and_then(|guard| guard.clone());
                if let Some(cb) = cb {
                    cb(event);
                }
                Ok(())
            });
        let _ = toast.Activated(&activated);

        let notif_id = notification.id.clone();
        let handler_ref = Arc::clone(&self.action_handler);
        let dismissed =
            TypedEventHandler::<ToastNotification, ToastDismissedEventArgs>::new(move |_, args| {
                if let Some(event_args) = args
                    && event_args.Reason().ok() == Some(ToastDismissalReason::UserCanceled)
                {
                    let cb = handler_ref.lock().ok().and_then(|guard| guard.clone());
                    if let Some(cb) = cb {
                        cb(NotificationActionEvent {
                            event_type: "dismissed",
                            notification_id: notif_id.clone(),
                            action_id: None,
                            reply: None,
                        });
                    }
                }
                Ok(())
            });
        let _ = toast.Dismissed(&dismissed);

        self.notifier.Show(&toast)?;
        Ok(())
    }

    pub fn enabled(&self) -> Result<bool> {
        Ok(self.notifier.Setting()? == NotificationSetting::Enabled)
    }

    pub fn open_settings() -> Result<()> {
        open_settings_uri("ms-settings:notifications")
    }

    pub fn open_taskbar_settings() -> Result<()> {
        open_settings_uri("ms-settings:taskbar")
    }

    pub fn open_sound_settings() -> Result<()> {
        open_settings_uri("ms-settings:sound")
    }

    pub(crate) fn open_startup_settings() -> Result<()> {
        open_startup_settings()
    }

    pub fn startup_shortcut_exists() -> Result<bool> {
        let path = startup_shortcut_path()?;
        let Some(target) = shortcut_target(&path)? else {
            return Ok(false);
        };
        let executable = std::env::current_exe()?;
        Ok(target.eq_ignore_ascii_case(&executable.to_string_lossy()))
    }

    pub fn startup_disabled_by_system() -> Result<bool> {
        startup_disabled_by_system()
    }

    pub fn set_startup_shortcut(enabled: bool, config: &Path) -> Result<()> {
        let path = startup_shortcut_path()?;
        if !enabled {
            if let Some(target) = shortcut_target(&path)? {
                let executable = std::env::current_exe()?;
                anyhow::ensure!(
                    target.eq_ignore_ascii_case(&executable.to_string_lossy()),
                    "Refusing to remove a startup shortcut owned by another application"
                );
                std::fs::remove_file(path).context("Remove login startup shortcut")?;
            }
            return Ok(());
        }
        let executable = std::env::current_exe()?;
        if let Some(target) = shortcut_target(&path)? {
            anyhow::ensure!(
                target.eq_ignore_ascii_case(&executable.to_string_lossy()),
                "Refusing to overwrite a startup shortcut owned by another application"
            );
        }
        let config = std::path::absolute(config)?;
        let mut args = OsString::from("\"");
        args.push(config.as_os_str());
        args.push("\" --background");
        save_shortcut(&path, &executable, &args, config.parent(), false)?;
        if startup_disabled_by_system()? {
            open_startup_settings()?;
        }
        Ok(())
    }
}

fn open_startup_settings() -> Result<()> {
    open_settings_uri("ms-settings:startupapps")
}

fn open_settings_uri(uri: &str) -> Result<()> {
    let uri = wide(OsStr::new(uri));
    // SAFETY: `uri` is NUL-terminated UTF-16; ShellExecuteW reports dispatch success independently of Explorer's process lifetime.
    let result = unsafe {
        ShellExecuteW(
            HWND::default(),
            w!("open"),
            PCWSTR(uri.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    anyhow::ensure!(
        result.0 as usize > 32,
        "Could not open Windows Settings URI"
    );
    Ok(())
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

fn register_shortcut(config: &Path) -> Result<()> {
    let executable = std::env::current_exe()?;
    let config = std::path::absolute(config)?;
    let mut args = OsString::from("\"");
    args.push(config.as_os_str());
    args.push("\"");
    // SAFETY: `SHGetKnownFolderPath` returns a COM-allocated NUL-terminated UTF-16 path freed by `take_co_os_string`.
    let directory = unsafe {
        let folder = SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, HANDLE::default())?;
        take_co_os_string(folder)
    };
    let shortcut = Path::new(&directory).join("HexaAgent.lnk");
    save_shortcut(&shortcut, &executable, &args, config.parent(), true)?;
    Ok(())
}

fn startup_shortcut_path() -> Result<PathBuf> {
    // SAFETY: `SHGetKnownFolderPath` returns a COM-allocated NUL-terminated UTF-16 path freed by `take_co_os_string`.
    let directory = unsafe {
        let folder = SHGetKnownFolderPath(&FOLDERID_Startup, KF_FLAG_DEFAULT, HANDLE::default())?;
        PathBuf::from(take_co_os_string(folder))
    };
    Ok(directory.join("HexaAgent.lnk"))
}

fn shortcut_target(path: &Path) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    let _com = ComGuard::init_or_existing(COINIT_APARTMENTTHREADED)
        .context("Initialize COM for shortcut operations")?;
    // SAFETY: COM is initialized and path is NUL-terminated for Load.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.cast::<IPersistFile>()?
            .Load(PCWSTR(wide(path.as_os_str()).as_ptr()), STGM_READ)?;
        let mut buffer = vec![0u16; 32768];
        link.GetPath(&mut buffer, std::ptr::null_mut(), 0)?;
        let end = buffer
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(buffer.len());
        Ok(Some(String::from_utf16_lossy(&buffer[..end])))
    }
}

fn save_shortcut(
    path: &Path,
    executable: &Path,
    args: &OsStr,
    working_dir: Option<&Path>,
    notification: bool,
) -> Result<()> {
    let _com = ComGuard::init_or_existing(COINIT_APARTMENTTHREADED)
        .context("Initialize COM for shortcut operations")?;
    // SAFETY: COM is initialized. PCWSTR values remain live through each call.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(PCWSTR(wide(executable.as_os_str()).as_ptr()))?;
        link.SetArguments(PCWSTR(wide(args).as_ptr()))?;
        if let Some(directory) = working_dir {
            link.SetWorkingDirectory(PCWSTR(wide(directory.as_os_str()).as_ptr()))?;
        }
        link.SetDescription(w!("HexaAgent"))?;
        let icon = executable.with_file_name("hexa-agent.ico");
        if icon.is_file() {
            link.SetIconLocation(PCWSTR(wide(icon.as_os_str()).as_ptr()), 0)?;
        }
        if notification {
            let properties: IPropertyStore = link.cast()?;
            let mut id = PROPVARIANT::default();
            PropVariantChangeType(
                &mut id,
                &PROPVARIANT::from(APP_ID),
                PVCHF_DEFAULT,
                VT_LPWSTR,
            )?;
            properties.SetValue(&PKEY_AppUserModel_ID, &id)?;
            properties.SetValue(
                &PKEY_AppUserModel_ToastActivatorCLSID,
                &InitPropVariantFromCLSID(&TOAST_ACTIVATOR)?,
            )?;
            properties.Commit()?;
        }
        link.cast::<IPersistFile>()?
            .Save(PCWSTR(wide(path.as_os_str()).as_ptr()), true)?;
    }
    Ok(())
}

fn startup_disabled_by_system() -> Result<bool> {
    const KEY: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\StartupFolder";
    let key_name = wide(OsStr::new(KEY));
    let value_name = wide(OsStr::new("HexaAgent.lnk"));
    let mut key = HKEY::default();
    // SAFETY: Read-only access; both names are NUL-terminated and output is valid.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_name.as_ptr()),
            0,
            KEY_READ,
            &mut key,
        )
    };
    if status.0 == 2 {
        return Ok(false);
    }
    status.ok().context("Read Windows startup approval state")?;
    let mut value_type = REG_BINARY;
    let mut data = [0u8; 12];
    let mut size = data.len() as u32;
    // SAFETY: `key`, value name, and writable data buffer remain valid through the call.
    let query = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut value_type),
            Some(data.as_mut_ptr()),
            Some(&mut size),
        )
    };
    // SAFETY: `key` is an owned registry handle opened by `RegOpenKeyExW` above.
    let _ = unsafe { RegCloseKey(key) };
    if query.0 == 2 {
        return Ok(false);
    }
    query.ok().context("Read Windows startup approval value")?;
    Ok(value_type == REG_BINARY
        && size >= 4
        && u32::from_le_bytes([data[0], data[1], data[2], data[3]]) == 3)
}
