//! Windows 11 Widgets Board provider (`Microsoft.Windows.Widgets.Providers.IWidgetProvider`)
//! and External Location (Sparse) MSIX registration helpers.
#![allow(non_snake_case)]

use super::{ExecuteAction, WidgetSnapshot, WidgetStore, adaptive_card};
use crate::logging::log;
use anyhow::{Context, Result, bail};
use std::{
    collections::HashMap,
    ffi::c_void,
    path::PathBuf,
    process::Command,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use windows::{
    Win32::System::{
        Com::{
            CLSCTX_LOCAL_SERVER, CoRegisterClassObject, CoRevokeClassObject, IClassFactory,
            IClassFactory_Impl, REGCLS_MULTIPLEUSE,
        },
        WinRT::{RO_INIT_MULTITHREADED, RoGetActivationFactory, RoInitialize},
    },
    core::{
        GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, Interface, Result as WinResult, implement,
        interface,
    },
};

pub const WIDGET_PROVIDER_CLSID: GUID = GUID::from_u128(0xA7E4C912_3B8D_4F1E_9C62_81D5E3A047B1);
const SPARSE_PACKAGE_NAME: &str = "HexaTech.HexaAgent";

// Verified WinRT IIDs & vtable order from Microsoft.Windows.Widgets.winmd (WindowsAppSDK).
// In windows-core 0.58, `#[interface]` derives from `IUnknown`; WinRT interfaces start with
// the 3 standard `IInspectable` vtable slots (`GetIids`, `GetRuntimeClassName`, `GetTrustLevel`).
#[interface("903c518b-40bc-5bc6-88f7-af9d81c0cdc1")]
unsafe trait IWidgetContext: IUnknown {
    unsafe fn GetIids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT;
    unsafe fn GetRuntimeClassName(&self, name: *mut *mut c_void) -> HRESULT;
    unsafe fn GetTrustLevel(&self, level: *mut i32) -> HRESULT;
    unsafe fn get_Id(&self, value: *mut *mut c_void) -> HRESULT;
    unsafe fn get_DefinitionId(&self, value: *mut *mut c_void) -> HRESULT;
    unsafe fn get_Size(&self, value: *mut i32) -> HRESULT;
    unsafe fn get_IsActive(&self, value: *mut bool) -> HRESULT;
}

#[interface("c593cc57-04b9-52ca-88ad-46fea21ea340")]
unsafe trait IWidgetActionInvokedArgs: IUnknown {
    unsafe fn GetIids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT;
    unsafe fn GetRuntimeClassName(&self, name: *mut *mut c_void) -> HRESULT;
    unsafe fn GetTrustLevel(&self, level: *mut i32) -> HRESULT;
    unsafe fn get_WidgetContext(&self, value: *mut *mut c_void) -> HRESULT;
    unsafe fn get_Verb(&self, value: *mut *mut c_void) -> HRESULT;
    unsafe fn get_Data(&self, value: *mut *mut c_void) -> HRESULT;
    unsafe fn get_CustomState(&self, value: *mut *mut c_void) -> HRESULT;
}

#[interface("2c226d54-2252-576b-a197-370b28d25c2f")]
unsafe trait IWidgetContextChangedArgs: IUnknown {
    unsafe fn GetIids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT;
    unsafe fn GetRuntimeClassName(&self, name: *mut *mut c_void) -> HRESULT;
    unsafe fn GetTrustLevel(&self, level: *mut i32) -> HRESULT;
    unsafe fn get_WidgetContext(&self, value: *mut *mut c_void) -> HRESULT;
}

#[interface("5c5774cc-72a0-452d-b9ed-075c0dd25eed")]
unsafe trait IWidgetProvider: IUnknown {
    unsafe fn GetIids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT;
    unsafe fn GetRuntimeClassName(&self, name: *mut *mut c_void) -> HRESULT;
    unsafe fn GetTrustLevel(&self, level: *mut i32) -> HRESULT;
    unsafe fn CreateWidget(&self, widget_context: *mut c_void) -> HRESULT;
    unsafe fn DeleteWidget(&self, widget_id: *mut c_void, custom_state: *mut c_void) -> HRESULT;
    unsafe fn OnActionInvoked(&self, action_invoked_args: *mut c_void) -> HRESULT;
    unsafe fn OnWidgetContextChanged(&self, context_changed_args: *mut c_void) -> HRESULT;
    unsafe fn Activate(&self, widget_context: *mut c_void) -> HRESULT;
    unsafe fn Deactivate(&self, widget_id: *mut c_void) -> HRESULT;
}

#[interface("b09ca8f7-7424-5687-baaf-7dd6fa639672")]
unsafe trait IWidgetUpdateRequestOptions: IUnknown {
    unsafe fn GetIids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT;
    unsafe fn GetRuntimeClassName(&self, name: *mut *mut c_void) -> HRESULT;
    unsafe fn GetTrustLevel(&self, level: *mut i32) -> HRESULT;
    unsafe fn get_WidgetId(&self, value: *mut *mut c_void) -> HRESULT;
    unsafe fn get_Template(&self, value: *mut *mut c_void) -> HRESULT;
    unsafe fn put_Template(&self, value: *mut c_void) -> HRESULT;
    unsafe fn get_Data(&self, value: *mut *mut c_void) -> HRESULT;
    unsafe fn put_Data(&self, value: *mut c_void) -> HRESULT;
    unsafe fn get_CustomState(&self, value: *mut *mut c_void) -> HRESULT;
    unsafe fn put_CustomState(&self, value: *mut c_void) -> HRESULT;
}

#[interface("e0e00af8-1d10-57a8-9419-3f568e854daa")]
unsafe trait IWidgetUpdateRequestOptionsFactory: IUnknown {
    unsafe fn GetIids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT;
    unsafe fn GetRuntimeClassName(&self, name: *mut *mut c_void) -> HRESULT;
    unsafe fn GetTrustLevel(&self, level: *mut i32) -> HRESULT;
    unsafe fn CreateInstance(&self, widget_id: *mut c_void, value: *mut *mut c_void) -> HRESULT;
}

#[interface("71cb10c0-671e-48e3-b995-207940397123")]
unsafe trait IWidgetManager: IUnknown {
    unsafe fn GetIids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT;
    unsafe fn GetRuntimeClassName(&self, name: *mut *mut c_void) -> HRESULT;
    unsafe fn GetTrustLevel(&self, level: *mut i32) -> HRESULT;
    unsafe fn UpdateWidget(&self, widget_update_request_options: *mut c_void) -> HRESULT;
    unsafe fn GetWidgetIds(&self, count: *mut u32, value: *mut *mut *mut c_void) -> HRESULT;
    unsafe fn GetWidgetInfo(&self, widget_id: *mut c_void, value: *mut *mut c_void) -> HRESULT;
    unsafe fn GetWidgetInfos(&self, count: *mut u32, value: *mut *mut *mut c_void) -> HRESULT;
    unsafe fn DeleteWidget(&self, widget_id: *mut c_void) -> HRESULT;
}

#[interface("7f233b06-28e5-5e2b-8c04-a4fa747c28c7")]
unsafe trait IWidgetManagerStatics: IUnknown {
    unsafe fn GetIids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT;
    unsafe fn GetRuntimeClassName(&self, name: *mut *mut c_void) -> HRESULT;
    unsafe fn GetTrustLevel(&self, level: *mut i32) -> HRESULT;
    unsafe fn GetDefault(&self, value: *mut *mut c_void) -> HRESULT;
}

#[derive(Clone, Debug)]
struct ActiveWidget {
    definition_id: String,
    size: i32,
    selected_entity: Option<String>,
    custom_name: Option<String>,
    editing: bool,
}

struct ProviderState {
    store: Mutex<Option<Arc<WidgetStore>>>,
    instances: Mutex<HashMap<String, ActiveWidget>>,
    running: AtomicBool,
    stop_thread: Mutex<Option<thread::Thread>>,
}

impl ProviderState {
    fn current_store(&self) -> Option<Arc<WidgetStore>> {
        self.store.lock().ok().and_then(|g| g.clone())
    }
}

static PROVIDER_STATE: OnceLock<Arc<ProviderState>> = OnceLock::new();

fn hstring_from_raw(raw: *mut c_void) -> String {
    if raw.is_null() {
        return String::new();
    }
    // SAFETY: `raw` is an HSTRING owned by us from a WinRT getter; `HSTRING::from_abi` adopts and frees it.
    let hs: HSTRING = unsafe { std::mem::transmute(raw) };
    hs.to_string_lossy()
}

fn hstring_from_borrowed(raw: *mut c_void) -> String {
    if raw.is_null() {
        return String::new();
    }
    // SAFETY: `raw` is a borrowed WinRT HSTRING parameter; we read without taking ownership.
    let hs =
        unsafe { std::mem::ManuallyDrop::new(std::mem::transmute::<*mut c_void, HSTRING>(raw)) };
    hs.to_string_lossy()
}

fn read_context(raw: *mut c_void) -> Option<(String, String, i32)> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a borrowed `IWidgetContext` pointer passed by Windows Widgets host.
    let ctx = unsafe { IWidgetContext::from_raw_borrowed(&raw) }?;
    let mut id_raw = std::ptr::null_mut();
    let mut def_raw = std::ptr::null_mut();
    let mut size = 1i32;
    // SAFETY: Valid COM calls on `IWidgetContext`.
    unsafe {
        if ctx.get_Id(&mut id_raw).is_err() {
            return None;
        }
        let _ = ctx.get_DefinitionId(&mut def_raw);
        let _ = ctx.get_Size(&mut size);
    }
    Some((hstring_from_raw(id_raw), hstring_from_raw(def_raw), size))
}

fn snapshot_for_instance(store: &WidgetStore, inst: &ActiveWidget) -> WidgetSnapshot {
    if inst.editing || inst.selected_entity.is_none() {
        return store.list_entities(None);
    }
    let snap = store.snapshot();
    if snap.items.is_empty() {
        store.list_entities(None)
    } else {
        snap
    }
}

fn push_widget_update(widget_id: &str, inst: &ActiveWidget, snapshot: &WidgetSnapshot) {
    let card = if inst.definition_id == "HexaSingleEntity" {
        adaptive_card::single_entity_card(
            snapshot,
            inst.selected_entity.as_deref(),
            inst.custom_name.as_deref(),
            inst.editing,
        )
    } else {
        let max_items = if inst.size >= 2 { 8 } else { 4 };
        adaptive_card::dashboard_card(snapshot, max_items)
    };
    let template = card.to_string();

    // SAFETY: Activates Windows App Runtime `WidgetManager` and `WidgetUpdateRequestOptions` if present.
    unsafe {
        let mgr_class = HSTRING::from("Microsoft.Windows.Widgets.Providers.WidgetManager");
        let Ok(statics) = RoGetActivationFactory::<IWidgetManagerStatics>(&mgr_class) else {
            return;
        };
        let mut mgr_raw = std::ptr::null_mut();
        if statics.GetDefault(&mut mgr_raw).is_err() || mgr_raw.is_null() {
            return;
        }
        let mgr = IWidgetManager::from_raw(mgr_raw);

        let opt_class =
            HSTRING::from("Microsoft.Windows.Widgets.Providers.WidgetUpdateRequestOptions");
        let Ok(factory) = RoGetActivationFactory::<IWidgetUpdateRequestOptionsFactory>(&opt_class)
        else {
            return;
        };
        let wid = HSTRING::from(widget_id);
        let mut opt_raw = std::ptr::null_mut();
        if factory
            .CreateInstance(wid.as_ptr() as *mut c_void, &mut opt_raw)
            .is_err()
            || opt_raw.is_null()
        {
            return;
        }
        let opts = IWidgetUpdateRequestOptions::from_raw(opt_raw);
        let tmpl_hs = HSTRING::from(template);
        let data_hs = HSTRING::from("{}");
        let _ = opts.put_Template(tmpl_hs.as_ptr() as *mut c_void);
        let _ = opts.put_Data(data_hs.as_ptr() as *mut c_void);
        let _ = mgr.UpdateWidget(opts.as_raw());
    }
}

#[implement(IWidgetProvider)]
struct HexaWidgetProvider {
    state: Arc<ProviderState>,
}

impl IWidgetProvider_Impl for HexaWidgetProvider_Impl {
    unsafe fn GetIids(&self, count: *mut u32, iids: *mut *mut GUID) -> HRESULT {
        if !count.is_null() {
            // SAFETY: Caller passed a valid out pointer for `count`.
            unsafe { *count = 0 };
        }
        if !iids.is_null() {
            // SAFETY: Caller passed a valid out pointer for `iids`.
            unsafe { *iids = std::ptr::null_mut() };
        }
        HRESULT(0)
    }

    unsafe fn GetRuntimeClassName(&self, name: *mut *mut c_void) -> HRESULT {
        if !name.is_null() {
            // SAFETY: Caller passed a valid out pointer for `name`.
            unsafe { *name = std::ptr::null_mut() };
        }
        HRESULT(0)
    }

    unsafe fn GetTrustLevel(&self, level: *mut i32) -> HRESULT {
        if !level.is_null() {
            // SAFETY: Caller passed a valid out pointer for `level`.
            unsafe { *level = 0 };
        }
        HRESULT(0)
    }

    unsafe fn CreateWidget(&self, widget_context: *mut c_void) -> HRESULT {
        if let Some((id, def, size)) = read_context(widget_context) {
            let inst = ActiveWidget {
                definition_id: def,
                size,
                selected_entity: None,
                custom_name: None,
                editing: false,
            };
            if let Ok(mut guard) = self.state.instances.lock() {
                guard.insert(id.clone(), inst.clone());
            }
            if let Some(store) = self.state.current_store() {
                let snap = snapshot_for_instance(&store, &inst);
                push_widget_update(&id, &inst, &snap);
            }
        }
        HRESULT(0)
    }

    unsafe fn DeleteWidget(&self, widget_id: *mut c_void, _custom_state: *mut c_void) -> HRESULT {
        let id = hstring_from_borrowed(widget_id);
        if let Ok(mut guard) = self.state.instances.lock() {
            guard.remove(&id);
        }
        HRESULT(0)
    }

    unsafe fn OnActionInvoked(&self, action_invoked_args: *mut c_void) -> HRESULT {
        if action_invoked_args.is_null() {
            return HRESULT(0);
        }
        // SAFETY: `action_invoked_args` is a borrowed `IWidgetActionInvokedArgs`.
        let Some(args) =
            (unsafe { IWidgetActionInvokedArgs::from_raw_borrowed(&action_invoked_args) })
        else {
            return HRESULT(0);
        };
        let mut ctx_raw = std::ptr::null_mut();
        let mut verb_raw = std::ptr::null_mut();
        let mut data_raw = std::ptr::null_mut();
        // SAFETY: Valid COM calls on `IWidgetActionInvokedArgs`.
        unsafe {
            let _ = args.get_WidgetContext(&mut ctx_raw);
            let _ = args.get_Verb(&mut verb_raw);
            let _ = args.get_Data(&mut data_raw);
        }
        let ctx_info = if ctx_raw.is_null() {
            None
        } else {
            let info = read_context(ctx_raw);
            // SAFETY: `ctx_raw` was returned by `get_WidgetContext` and must be released.
            let _ = unsafe { IWidgetContext::from_raw(ctx_raw) };
            info
        };
        let verb = hstring_from_raw(verb_raw);
        let data = hstring_from_raw(data_raw);

        let parsed_data = serde_json::from_str::<serde_json::Value>(&data).ok();
        let target_id = parsed_data
            .as_ref()
            .and_then(|v| v["entity_id"].as_str().or_else(|| v["id"].as_str()))
            .map(str::to_owned);
        let custom_name = parsed_data
            .as_ref()
            .and_then(|v| v["custom_name"].as_str())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let Some(store) = self.state.current_store() else {
            return HRESULT(0);
        };
        let state = Arc::clone(&self.state);
        let _ = thread::Builder::new()
            .name("win-widget-action".into())
            .spawn(move || {
                match verb.as_str() {
                    "edit_config" => {
                        if let Some((wid, _, _)) = &ctx_info
                            && let Ok(mut guard) = state.instances.lock()
                            && let Some(inst) = guard.get_mut(wid)
                        {
                            inst.editing = true;
                        }
                    }
                    "save_config" => {
                        if let Some(id) = target_id.as_deref()
                            && !id.is_empty()
                        {
                            let _ = store.entity_state(id);
                            if let Some((wid, _, _)) = &ctx_info
                                && let Ok(mut guard) = state.instances.lock()
                                && let Some(inst) = guard.get_mut(wid)
                            {
                                inst.selected_entity = Some(id.to_owned());
                                inst.custom_name = custom_name;
                                inst.editing = false;
                            }
                        }
                    }
                    "trigger" => {
                        if let Some(id) = target_id {
                            let _ = store.execute(&id, ExecuteAction::Trigger);
                        }
                    }
                    "toggle" => {
                        if let Some(id) = target_id {
                            let _ = store.execute(&id, ExecuteAction::Toggle);
                        }
                    }
                    "refresh" => {
                        if let Some(id) = target_id {
                            let _ = store.execute(&id, ExecuteAction::Refresh);
                        }
                    }
                    "refresh_all" => {
                        let _ = store.refresh_all();
                    }
                    _ => {}
                }
                if let Some((wid, _, _)) = ctx_info
                    && let Ok(guard) = state.instances.lock()
                    && let Some(inst) = guard.get(&wid)
                {
                    let snap = snapshot_for_instance(&store, inst);
                    push_widget_update(&wid, inst, &snap);
                }
            });
        HRESULT(0)
    }

    unsafe fn OnWidgetContextChanged(&self, context_changed_args: *mut c_void) -> HRESULT {
        if context_changed_args.is_null() {
            return HRESULT(0);
        }
        // SAFETY: `context_changed_args` is a borrowed `IWidgetContextChangedArgs`.
        let Some(args) =
            (unsafe { IWidgetContextChangedArgs::from_raw_borrowed(&context_changed_args) })
        else {
            return HRESULT(0);
        };
        let mut ctx_raw = std::ptr::null_mut();
        // SAFETY: Valid COM call on `IWidgetContextChangedArgs`.
        unsafe {
            let _ = args.get_WidgetContext(&mut ctx_raw);
        }
        if !ctx_raw.is_null() {
            let info = read_context(ctx_raw);
            // SAFETY: Release owned `IWidgetContext` returned by `get_WidgetContext`.
            let _ = unsafe { IWidgetContext::from_raw(ctx_raw) };
            if let Some((id, def, size)) = info {
                let updated = {
                    let Ok(mut guard) = self.state.instances.lock() else {
                        return HRESULT(0);
                    };
                    let entry = guard.entry(id.clone()).or_insert_with(|| ActiveWidget {
                        definition_id: def,
                        size,
                        selected_entity: None,
                        custom_name: None,
                        editing: false,
                    });
                    entry.size = size;
                    entry.clone()
                };
                if let Some(store) = self.state.current_store() {
                    let snap = snapshot_for_instance(&store, &updated);
                    push_widget_update(&id, &updated, &snap);
                }
            }
        }
        HRESULT(0)
    }

    unsafe fn Activate(&self, widget_context: *mut c_void) -> HRESULT {
        if let Some((id, def, size)) = read_context(widget_context) {
            let inst = {
                let Ok(mut guard) = self.state.instances.lock() else {
                    return HRESULT(0);
                };
                guard
                    .entry(id.clone())
                    .or_insert_with(|| ActiveWidget {
                        definition_id: def,
                        size,
                        selected_entity: None,
                        custom_name: None,
                        editing: false,
                    })
                    .clone()
            };
            if let Some(store) = self.state.current_store() {
                let snap = snapshot_for_instance(&store, &inst);
                push_widget_update(&id, &inst, &snap);
            }
        }
        HRESULT(0)
    }

    unsafe fn Deactivate(&self, _widget_id: *mut c_void) -> HRESULT {
        HRESULT(0)
    }
}

#[implement(IClassFactory)]
struct ProviderFactory {
    state: Arc<ProviderState>,
}

impl IClassFactory_Impl for ProviderFactory_Impl {
    fn CreateInstance(
        &self,
        outer: Option<&IUnknown>,
        iid: *const GUID,
        object: *mut *mut c_void,
    ) -> WinResult<()> {
        if outer.is_some() {
            return Err(windows::Win32::Foundation::CLASS_E_NOAGGREGATION.into());
        }
        let provider: IWidgetProvider = HexaWidgetProvider {
            state: Arc::clone(&self.state),
        }
        .into();
        // SAFETY: `iid` and `object` are provided by COM runtime.
        unsafe { provider.query(iid, object).ok() }
    }

    fn LockServer(&self, _lock: windows::Win32::Foundation::BOOL) -> WinResult<()> {
        Ok(())
    }
}

pub fn start_provider(store: Arc<WidgetStore>) {
    let state = PROVIDER_STATE
        .get_or_init(|| {
            Arc::new(ProviderState {
                store: Mutex::new(None),
                instances: Mutex::new(HashMap::new()),
                running: AtomicBool::new(false),
                stop_thread: Mutex::new(None),
            })
        })
        .clone();
    if let Ok(mut slot) = state.store.lock() {
        *slot = Some(Arc::clone(&store));
    }
    if state.running.swap(true, Ordering::AcqRel) {
        return;
    }
    let log_path = store.config_path().to_owned();
    let thread_state = Arc::clone(&state);
    if let Ok(handle) = thread::Builder::new()
        .name("win-widget-com".into())
        .spawn(move || {
            // SAFETY: Initializes WinRT MTA on this dedicated background thread.
            if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
                thread_state.running.store(false, Ordering::Release);
                return;
            }
            let factory: IClassFactory = ProviderFactory {
                state: Arc::clone(&thread_state),
            }
            .into();
            // SAFETY: Registers our `IWidgetProvider` class factory for Windows 11 Widgets Board activation.
            let cookie = match unsafe {
                CoRegisterClassObject(
                    &WIDGET_PROVIDER_CLSID,
                    &factory,
                    CLSCTX_LOCAL_SERVER,
                    REGCLS_MULTIPLEUSE,
                )
            } {
                Ok(cookie) => cookie,
                Err(error) => {
                    log(
                        &log_path,
                        &format!("Windows widget COM registration skipped: {error}"),
                    );
                    thread_state.running.store(false, Ordering::Release);
                    return;
                }
            };
            while thread_state.running.load(Ordering::Acquire) {
                thread::park();
            }
            // SAFETY: Revokes our previously registered COM class object when widgets are turned off.
            let _ = unsafe { CoRevokeClassObject(cookie) };
        })
        && let Ok(mut slot) = state.stop_thread.lock()
    {
        *slot = Some(handle.thread().clone());
    }
}

pub fn stop_provider() {
    let Some(state) = PROVIDER_STATE.get() else {
        return;
    };
    state.running.store(false, Ordering::Release);
    if let Ok(mut slot) = state.stop_thread.lock()
        && let Some(t) = slot.take()
    {
        t.unpark();
    }
    if let Ok(mut slot) = state.store.lock() {
        *slot = None;
    }
    if let Ok(mut guard) = state.instances.lock() {
        guard.clear();
        guard.shrink_to_fit();
    }
}

pub fn notify_snapshot_updated(snapshot: &WidgetSnapshot) {
    let Some(state) = PROVIDER_STATE.get() else {
        return;
    };
    let active: Vec<(String, ActiveWidget)> = state
        .instances
        .lock()
        .map(|g| {
            g.iter()
                .filter(|(_, v)| !v.editing)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    if active.is_empty() {
        return;
    }
    let snapshot = snapshot.clone();
    let _ = thread::Builder::new()
        .name("win-widget-push".into())
        .spawn(move || {
            // SAFETY: Initializes WinRT MTA for outbound `WidgetManager::UpdateWidget` calls.
            let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
            for (id, inst) in active {
                push_widget_update(&id, &inst, &snapshot);
            }
        });
}

fn sparse_msix_path() -> Result<(PathBuf, PathBuf)> {
    let exe = std::env::current_exe().context("Locate hexa-agent.exe")?;
    let dir = exe
        .parent()
        .context("Locate HexaAgent install directory")?
        .to_path_buf();
    let msix = dir.join("HexaAgentWidgets.msix");
    Ok((dir, msix))
}

pub fn is_sparse_package_registered() -> bool {
    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!(
                "if (Get-AppxPackage -Name '{SPARSE_PACKAGE_NAME}' -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 1 }}"
            ),
        ])
        .status()
        .is_ok_and(|s| s.success())
}

pub fn register_sparse_package() -> Result<String> {
    let (dir, msix) = sparse_msix_path()?;
    if !msix.is_file() {
        bail!("HexaAgentWidgets.msix not found next to hexa-agent.exe");
    }
    let msix_str = msix.to_string_lossy().replace('\'', "''");
    let dir_str = dir.to_string_lossy().replace('\'', "''");
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("Add-AppxPackage -Path '{msix_str}' -ExternalLocation '{dir_str}'"),
        ])
        .output()
        .context("Run Add-AppxPackage")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "Windows widget registration failed (requires signed MSIX or Developer Mode): {}",
            stderr.trim()
        );
    }
    Ok("Registered Windows 11 Widgets Board provider. Press Win+W to pin HexaAgent.".into())
}

pub fn unregister_sparse_package() -> Result<String> {
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("Get-AppxPackage -Name '{SPARSE_PACKAGE_NAME}' | Remove-AppxPackage"),
        ])
        .output()
        .context("Run Remove-AppxPackage")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "Failed to unregister Windows widget package: {}",
            stderr.trim()
        );
    }
    Ok("Unregistered Windows 11 Widgets Board provider.".into())
}
