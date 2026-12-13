use super::{
    super::mic_icon, LocalAction, LocalNotification, MAX_STACKED_NOTIFICATIONS,
    NotificationCategory, NotificationStack,
};
use crate::{
    agent::{InboundNotification, NotificationActionEvent, session_os},
    logging::log,
    windows_com::{ComGuard, take_co_os_string},
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    ffi::{OsStr, OsString, c_void},
    fmt::Write as _,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows::{
    Data::Xml::Dom::XmlDocument,
    Foundation::{DateTime, IReference, PropertyValue, TypedEventHandler},
    UI::Notifications::{
        NotificationSetting, ToastDismissalReason, ToastDismissedEventArgs, ToastNotification,
        ToastNotificationManager, ToastNotifier,
    },
    Win32::{
        Foundation::{
            BOOL, CLASS_E_NOAGGREGATION, E_POINTER, ERROR_FILE_NOT_FOUND, HANDLE, HWND, WIN32_ERROR,
        },
        Storage::EnhancedStorage::{PKEY_AppUserModel_ID, PKEY_AppUserModel_ToastActivatorCLSID},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
                CoCreateInstance, CoRegisterClassObject, CoRevokeClassObject, IClassFactory,
                IClassFactory_Impl, IPersistFile, REGCLS_MULTIPLEUSE, STGM_READ,
                StructuredStorage::{
                    InitPropVariantFromCLSID, PVCHF_DEFAULT, PropVariantChangeType,
                },
            },
            Power::{
                DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY, POWERBROADCAST_SETTING,
                PowerSettingRegisterNotification, PowerSettingUnregisterNotification,
            },
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_BINARY,
                REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW,
                RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
            },
            Variant::VT_LPWSTR,
            WinRT::{RO_INIT_SINGLETHREADED, RoInitialize, RoUninitialize},
        },
        UI::{
            Notifications::{
                INotificationActivationCallback, INotificationActivationCallback_Impl,
                NOTIFICATION_USER_INPUT_DATA,
            },
            Shell::{
                FOLDERID_Programs, FOLDERID_Startup, IShellLinkW, KF_FLAG_DEFAULT,
                PropertiesSystem::IPropertyStore, QUNS_NOT_PRESENT, SHGetKnownFolderPath,
                SHQueryUserNotificationState, ShellExecuteW, ShellLink,
            },
            WindowsAndMessaging::{REGISTER_NOTIFICATION_FLAGS, SW_SHOWNORMAL},
        },
    },
    core::{
        GUID, HSTRING, IUnknown, Interface, PCWSTR, PROPVARIANT, Result as WinResult, implement, w,
    },
};

type ActionCallback = Arc<dyn Fn(NotificationActionEvent) + Send + Sync>;
type LocalActionCallback = Arc<dyn Fn(LocalAction) + Send + Sync>;

const APP_ID: &str = "com.hexatech.hexa-agent";
const LOCAL_GROUP: &str = "hexa-local";
const INBOUND_GROUP: &str = "ha-inbound";
const TOAST_ACTIVATOR: GUID = GUID::from_u128(0x16fc26d0_3f50_4102_a7b3_ada2a6998064);
const TOAST_ACTIVATOR_CLSID_SUBKEY: &str =
    r"Software\Classes\CLSID\{16fc26d0-3f50-4102-a7b3-ada2a6998064}";
const TOAST_ACTIVATOR_SERVER_SUBKEY: &str =
    r"Software\Classes\CLSID\{16fc26d0-3f50-4102-a7b3-ada2a6998064}\LocalServer32";
const LOCAL_TOAST_TTL: Duration = Duration::from_secs(120);
const WINDOWS_EPOCH_SECS: i64 = 11_644_473_600;
const GUID_SESSION_DISPLAY_STATUS: GUID = GUID::from_u128(0x2B84C20E_AD23_4DDF_93DB_05FFBD7EFCA5);
const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID::from_u128(0x6FE69556_704A_47A0_8F24_C28D936FDA47);
const DEVICE_NOTIFY_CALLBACK: REGISTER_NOTIFICATION_FLAGS = REGISTER_NOTIFICATION_FLAGS(2);
const PBT_POWERSETTINGCHANGE: u32 = 0x8013;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "k")]
enum ToastArgs {
    #[serde(rename = "l")]
    Local { a: String },
    #[serde(rename = "i")]
    Inbound { n: String, a: String },
}

#[implement(INotificationActivationCallback)]
struct ToastActivator {
    action_handler: Arc<Mutex<Option<ActionCallback>>>,
    local_action_handler: Arc<Mutex<Option<LocalActionCallback>>>,
}

impl INotificationActivationCallback_Impl for ToastActivator_Impl {
    fn Activate(
        &self,
        _appusermodelid: &PCWSTR,
        invokedargs: &PCWSTR,
        data: *const NOTIFICATION_USER_INPUT_DATA,
        count: u32,
    ) -> WinResult<()> {
        if invokedargs.is_null() {
            return Ok(());
        }
        // SAFETY: `invokedargs` is a valid NUL-terminated UTF-16 string supplied by Windows.
        let Ok(raw) = (unsafe { invokedargs.to_string() }) else {
            return Ok(());
        };
        let Ok(parsed) = serde_json::from_str::<ToastArgs>(&raw) else {
            return Ok(());
        };
        match parsed {
            ToastArgs::Local { a } => {
                if let Some(action) = LocalAction::from_id(&a) {
                    let cb = self
                        .local_action_handler
                        .lock()
                        .ok()
                        .and_then(|guard| guard.clone());
                    if let Some(cb) = cb {
                        cb(action);
                    }
                }
            }
            ToastArgs::Inbound { n, a } => {
                let mut reply = None;
                if !data.is_null() && count > 0 {
                    // SAFETY: Windows provides `count` initialized `NOTIFICATION_USER_INPUT_DATA` entries.
                    let entries = unsafe { std::slice::from_raw_parts(data, count as usize) };
                    for entry in entries {
                        if entry.Key.is_null() || entry.Value.is_null() {
                            continue;
                        }
                        // SAFETY: Both pointers are non-null NUL-terminated UTF-16 strings from Windows.
                        let pair = unsafe { (entry.Key.to_string(), entry.Value.to_string()) };
                        if let (Ok(key), Ok(val)) = pair
                            && key == "reply"
                            && !val.is_empty()
                        {
                            reply = Some(val);
                            break;
                        }
                    }
                }
                let action_id = if a.is_empty() {
                    Some("default".to_owned())
                } else {
                    Some(a)
                };
                let event = NotificationActionEvent {
                    event_type: if reply.is_some() { "reply" } else { "action" },
                    notification_id: n,
                    action_id,
                    reply,
                };
                let cb = self
                    .action_handler
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone());
                if let Some(cb) = cb {
                    cb(event);
                }
            }
        }
        Ok(())
    }
}

#[implement(IClassFactory)]
struct ToastActivatorFactory {
    action_handler: Arc<Mutex<Option<ActionCallback>>>,
    local_action_handler: Arc<Mutex<Option<LocalActionCallback>>>,
}

impl IClassFactory_Impl for ToastActivatorFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Option<&IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> WinResult<()> {
        if ppvobject.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: `ppvobject` was verified non-null above.
        unsafe { *ppvobject = std::ptr::null_mut() };
        if punkouter.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let activator: IUnknown = ToastActivator {
            action_handler: Arc::clone(&self.action_handler),
            local_action_handler: Arc::clone(&self.local_action_handler),
        }
        .into();
        // SAFETY: `riid` and `ppvobject` are valid COM out-parameters for `QueryInterface`.
        unsafe { activator.query(riid, ppvobject).ok() }
    }

    fn LockServer(&self, _flock: BOOL) -> WinResult<()> {
        Ok(())
    }
}

struct ComActivator(u32);

impl Drop for ComActivator {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid cookie returned by `CoRegisterClassObject` on this apartment.
        let _ = unsafe { CoRevokeClassObject(self.0) };
    }
}

struct DisplayObserver {
    handle: *mut c_void,
    state: *mut AtomicU8,
}

impl DisplayObserver {
    fn new() -> Self {
        unsafe extern "system" fn callback(
            context: *const c_void,
            event_type: u32,
            setting: *const c_void,
        ) -> u32 {
            if event_type == PBT_POWERSETTINGCHANGE && !context.is_null() && !setting.is_null() {
                // SAFETY: `context` points to our live `AtomicU8` until Drop unregisters;
                // `setting` points to a `POWERBROADCAST_SETTING` supplied by Windows.
                unsafe {
                    let atom = &*(context as *const AtomicU8);
                    let broadcast = &*(setting as *const POWERBROADCAST_SETTING);
                    if broadcast.DataLength >= 1 {
                        atom.store(broadcast.Data[0], Ordering::Release);
                    }
                }
            }
            0
        }

        // Default to 1 (PowerMonitorOn) until Windows delivers the initial state callback.
        let state = Box::into_raw(Box::new(AtomicU8::new(1)));
        let params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(callback),
            Context: state.cast(),
        };
        let mut handle = std::ptr::null_mut();
        for guid in [GUID_SESSION_DISPLAY_STATUS, GUID_CONSOLE_DISPLAY_STATE] {
            // SAFETY: `params` is passed as `HANDLE` when `DEVICE_NOTIFY_CALLBACK` is set.
            let reg = unsafe {
                PowerSettingRegisterNotification(
                    &guid,
                    DEVICE_NOTIFY_CALLBACK,
                    HANDLE((&params as *const DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS) as *mut _),
                    &mut handle,
                )
            };
            if reg == WIN32_ERROR(0) && !handle.is_null() {
                return Self { handle, state };
            }
        }
        // SAFETY: Registration failed, so no callback holds `state`.
        unsafe {
            drop(Box::from_raw(state));
        }
        Self {
            handle: std::ptr::null_mut(),
            state: std::ptr::null_mut(),
        }
    }

    fn is_on(&self) -> bool {
        if self.state.is_null() {
            return true;
        }
        // SAFETY: `self.state` remains live until `Drop`.
        unsafe { &*self.state }.load(Ordering::Acquire) == 1
    }
}

impl Drop for DisplayObserver {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` was returned by `PowerSettingRegisterNotification`.
            let _ =
                unsafe { PowerSettingUnregisterNotification(HPOWERNOTIFY(self.handle as isize)) };
        }
        if !self.state.is_null() {
            // SAFETY: Unregistration completed above before freeing `state`.
            unsafe {
                drop(Box::from_raw(self.state));
            }
        }
    }
}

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
    display: DisplayObserver,
    // Must drop before `_apartment` so `CoRevokeClassObject` runs while COM/WinRT is initialized.
    _com_activator: Option<ComActivator>,
    _apartment: Apartment,
}

impl Notifications {
    pub fn new(path: &Path) -> Result<Self> {
        // SAFETY: Called on the UI thread, which uses a single-threaded apartment.
        unsafe { RoInitialize(RO_INIT_SINGLETHREADED)? };
        let apartment = Apartment;
        if let Err(error) = register_com_server(path) {
            log(
                path,
                &format!("Toast COM server registration failed: {error:#}"),
            );
        }
        register_shortcut(path).context("Register Start menu notification identity")?;
        let action_handler = Arc::new(Mutex::new(None));
        let local_action_handler = Arc::new(Mutex::new(None));
        let factory: IClassFactory = ToastActivatorFactory {
            action_handler: Arc::clone(&action_handler),
            local_action_handler: Arc::clone(&local_action_handler),
        }
        .into();
        // SAFETY: STA is initialized on this thread; `factory` implements `IClassFactory`.
        let com_activator = match unsafe {
            CoRegisterClassObject(
                &TOAST_ACTIVATOR,
                &factory,
                CLSCTX_LOCAL_SERVER,
                REGCLS_MULTIPLEUSE,
            )
        } {
            Ok(cookie) => Some(ComActivator(cookie)),
            Err(error) => {
                log(
                    path,
                    &format!("Toast COM activator registration failed: {error:#}"),
                );
                None
            }
        };
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?;
        Ok(Self {
            notifier,
            config: path.into(),
            action_handler,
            local_action_handler,
            stacked: RefCell::new(NotificationStack::new(MAX_STACKED_NOTIFICATIONS)),
            next_stack_id: Cell::new(0),
            display: DisplayObserver::new(),
            _com_activator: com_activator,
            _apartment: apartment,
        })
    }

    pub fn clear(&self) {
        self.stacked.borrow_mut().clear();
        if let Ok(history) = ToastNotificationManager::History() {
            let _ = history.ClearWithId(&HSTRING::from(APP_ID));
        }
    }

    fn should_suppress_popup(&self) -> bool {
        if !self.display.is_on() {
            return true;
        }
        // SAFETY: `SHQueryUserNotificationState` is a read-only Win32 query.
        if unsafe { SHQueryUserNotificationState() }.ok() == Some(QUNS_NOT_PRESENT) {
            return true;
        }
        session_os::is_locked() == Some(true)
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
        let suppress = self.should_suppress_popup();
        let toast_node = xml.SelectSingleNode(&HSTRING::from("//toast"))?;
        if !notification.sound || suppress {
            let audio_el = xml.CreateElement(&HSTRING::from("audio"))?;
            audio_el.SetAttribute(&HSTRING::from("silent"), &HSTRING::from("true"))?;
            toast_node.AppendChild(&audio_el)?;
        }
        if let Some(button) = notification.action {
            let actions_el = xml.CreateElement(&HSTRING::from("actions"))?;
            let action_el = xml.CreateElement(&HSTRING::from("action"))?;
            action_el.SetAttribute(&HSTRING::from("content"), &HSTRING::from(button.title))?;
            let args = serde_json::to_string(&ToastArgs::Local {
                a: button.action.id().to_owned(),
            })?;
            action_el.SetAttribute(&HSTRING::from("arguments"), &HSTRING::from(&args))?;
            action_el.SetAttribute(
                &HSTRING::from("activationType"),
                &HSTRING::from("foreground"),
            )?;
            actions_el.AppendChild(&action_el)?;
            toast_node.AppendChild(&actions_el)?;
        }

        let toast = ToastNotification::CreateToastNotification(&xml)?;
        toast.SetGroup(&HSTRING::from(LOCAL_GROUP))?;
        if suppress {
            let _ = toast.SetSuppressPopup(true);
        }
        if !matches!(
            notification.category,
            NotificationCategory::ConnectionHealth
        ) {
            set_expiration(&toast, LOCAL_TOAST_TTL);
        }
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
        let suppress = self.should_suppress_popup();
        let toast_el = xml.DocumentElement()?;
        let launch = serde_json::to_string(&ToastArgs::Inbound {
            n: notification.id.clone(),
            a: "default".to_owned(),
        })?;
        toast_el.SetAttribute(&HSTRING::from("launch"), &HSTRING::from(&launch))?;
        let toast_node = xml.SelectSingleNode(&HSTRING::from("//toast"))?;
        if !notification.sound || suppress {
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
                let args = serde_json::to_string(&ToastArgs::Inbound {
                    n: notification.id.clone(),
                    a: button.id.clone(),
                })?;
                action_el.SetAttribute(&HSTRING::from("arguments"), &HSTRING::from(&args))?;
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
        if suppress {
            let _ = toast.SetSuppressPopup(true);
        }
        let tag = inbound_tag(&notification.id);
        if !tag.is_empty() {
            toast.SetTag(&HSTRING::from(&tag))?;
            self.track_stacked(INBOUND_GROUP, &tag);
        }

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

fn inbound_tag(id: &str) -> String {
    if id.chars().count() <= 16 {
        return id.to_owned();
    }
    let digest = Sha256::digest(id.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn windows_filetime_ticks(time: SystemTime) -> Option<i64> {
    let unix = time.duration_since(UNIX_EPOCH).ok()?;
    (unix.as_secs() as i64)
        .checked_add(WINDOWS_EPOCH_SECS)?
        .checked_mul(10_000_000)?
        .checked_add((unix.subsec_nanos() / 100) as i64)
}

fn set_expiration(toast: &ToastNotification, ttl: Duration) {
    let Some(target) = SystemTime::now().checked_add(ttl) else {
        return;
    };
    let Some(ticks) = windows_filetime_ticks(target) else {
        return;
    };
    if let Ok(boxed) = PropertyValue::CreateDateTime(DateTime {
        UniversalTime: ticks,
    }) && let Ok(reference) = boxed.cast::<IReference<DateTime>>()
    {
        let _ = toast.SetExpirationTime(&reference);
    }
}

fn register_com_server(config: &Path) -> Result<()> {
    let executable = std::env::current_exe()?;
    let config = std::path::absolute(config)?;
    let mut cmd = OsString::from("\"");
    cmd.push(executable.as_os_str());
    cmd.push("\" \"");
    cmd.push(config.as_os_str());
    cmd.push("\" --background");
    let cmd_wide = wide(&cmd);
    let subkey = wide(OsStr::new(TOAST_ACTIVATOR_SERVER_SUBKEY));
    let mut key = HKEY::default();
    // SAFETY: `subkey` is NUL-terminated UTF-16 and `key` receives the opened handle.
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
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
    .context("Create toast activator COM registry key")?;
    // SAFETY: `cmd_wide` is a live NUL-terminated UTF-16 buffer aligned to `u16`; byte slice is read-only.
    let bytes =
        unsafe { std::slice::from_raw_parts(cmd_wide.as_ptr().cast::<u8>(), cmd_wide.len() * 2) };
    // SAFETY: `key` is a valid opened registry key and `bytes` holds NUL-terminated UTF-16 for `REG_SZ`.
    let set = unsafe { RegSetValueExW(key, PCWSTR::null(), 0, REG_SZ, Some(bytes)) };
    // SAFETY: `key` is an owned handle opened by `RegCreateKeyExW` above.
    let _ = unsafe { RegCloseKey(key) };
    set.ok()
        .context("Write toast activator LocalServer32 command")?;
    Ok(())
}

pub fn unregister_com_server() {
    let subkey = wide(OsStr::new(TOAST_ACTIVATOR_CLSID_SUBKEY));
    // SAFETY: `subkey` is NUL-terminated UTF-16 under `HKEY_CURRENT_USER`.
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(subkey.as_ptr())) };
    if status != WIN32_ERROR(0) && status != ERROR_FILE_NOT_FOUND {
        let _ = status;
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbound_tag_preserves_short_ids_and_avoids_plugin_prefix_collisions() {
        assert_eq!(inbound_tag("door-alert"), "door-alert");
        assert_eq!(inbound_tag("0123456789abcdef"), "0123456789abcdef");

        let a = inbound_tag("plugin:hexa-localsend:session-1");
        let b = inbound_tag("plugin:hexa-localsend:session-2");
        assert_eq!(a.len(), 16);
        assert_eq!(b.len(), 16);
        assert_ne!(a, b);
        assert_eq!(a, inbound_tag("plugin:hexa-localsend:session-1"));
    }

    #[test]
    fn toast_args_roundtrip() {
        let local = ToastArgs::Local {
            a: LocalAction::Unmute.id().to_owned(),
        };
        let encoded = serde_json::to_string(&local).unwrap();
        assert_eq!(serde_json::from_str::<ToastArgs>(&encoded).unwrap(), local);

        let inbound = ToastArgs::Inbound {
            n: "plugin:hexa-localsend:abc:123".to_owned(),
            a: "default".to_owned(),
        };
        let encoded = serde_json::to_string(&inbound).unwrap();
        assert_eq!(
            serde_json::from_str::<ToastArgs>(&encoded).unwrap(),
            inbound
        );
    }

    #[test]
    fn windows_filetime_ticks_matches_unix_epoch() {
        assert_eq!(
            windows_filetime_ticks(UNIX_EPOCH),
            Some(WINDOWS_EPOCH_SECS * 10_000_000)
        );
    }
}
