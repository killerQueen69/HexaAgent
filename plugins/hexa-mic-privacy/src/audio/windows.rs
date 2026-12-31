use super::{Control, Input, Notify, Output, OutputCommand, Snapshot, WatchEvent, volume_percent};
use crate::windows_com::{ComGuard, take_co_string};
use ::windows::{
    Win32::{
        Foundation::{BOOL, CloseHandle, HWND, LPARAM, LRESULT, WPARAM},
        Media::Audio::{
            AudioSessionDisconnectReason, AudioSessionState, AudioSessionStateActive,
            AudioSessionStateExpired, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
            Endpoints::{IAudioEndpointVolume, IAudioEndpointVolumeCallback},
            IAudioSessionControl, IAudioSessionControl2, IAudioSessionEnumerator,
            IAudioSessionEvents, IAudioSessionManager2, IAudioSessionNotification, IMMDevice,
            IMMDeviceEnumerator, IMMNotificationClient, MMDeviceEnumerator, eCapture, eMultimedia,
            eRender,
        },
        System::Com::Marshal::CoMarshalInterThreadInterfaceInStream,
        System::Com::StructuredStorage::CoGetInterfaceAndReleaseStream,
        System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, IStream},
        System::Power::{
            DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY,
            PowerRegisterSuspendResumeNotification, PowerUnregisterSuspendResumeNotification,
        },
        System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
        UI::{
            Shell::PropertiesSystem::PROPERTYKEY,
            WindowsAndMessaging::{
                CreateWindowExW, DEVICE_NOTIFY_CALLBACK, DefWindowProcW, DestroyWindow,
                DispatchMessageW, GetMessageW, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND,
                PostMessageW, PostQuitMessage, RegisterClassW, TranslateMessage, UnregisterClassW,
                WNDCLASSW, WS_POPUP,
            },
        },
    },
    core::{ComObject, HRESULT, Interface, PCWSTR, PWSTR, implement},
};
use anyhow::{Context, Result};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    mem::ManuallyDrop,
    ptr,
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};

type TrackedSessions = Rc<RefCell<HashMap<String, Vec<IAudioSessionControl>>>>;

pub struct Audio {
    enumerator: IMMDeviceEnumerator,
    tracked_sessions: TrackedSessions,
    _com: ComGuard,
}
impl Audio {
    pub fn new() -> Result<Self> {
        let com = ComGuard::init(COINIT_MULTITHREADED)?;
        // SAFETY: COM is initialized on this thread by `com`.
        let enumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        Ok(Self {
            enumerator,
            tracked_sessions: Rc::default(),
            _com: com,
        })
    }
    pub fn inputs(&self) -> Result<super::Inputs> {
        // SAFETY: `self.enumerator` is a valid COM interface on this MTA thread.
        let (collection, count) = unsafe {
            let collection = self
                .enumerator
                .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
            let count = collection.GetCount()?;
            (collection, count)
        };
        let mut inputs = super::Inputs::default();
        for i in 0..count {
            let device = || -> Result<Option<Device>> {
                // SAFETY: `i < count` and `GetId` returns a COM-allocated UTF-16 string freed by `take_co_string`.
                let (device, id, endpoint) = unsafe {
                    let device = collection.Item(i)?;
                    let id = take_co_string(device.GetId()?)?;
                    let endpoint = device.Activate(CLSCTX_ALL, None)?;
                    (device, id, endpoint)
                };
                let live_sessions = capture_sessions(&device).ok();
                let tracked = self.tracked_sessions.borrow();
                let tracked_for_device = tracked.get(&id);
                let capture_clients = if live_sessions.is_some() || tracked_for_device.is_some() {
                    let mut seen = HashSet::new();
                    let mut clients = Vec::new();
                    for session in live_sessions
                        .iter()
                        .flatten()
                        .chain(tracked_for_device.into_iter().flatten())
                    {
                        if let Some(sid) = session_id(session)
                            && !seen.insert(sid)
                        {
                            continue;
                        }
                        if let Some(client) = active_session_client(session) {
                            clients.push(client);
                        }
                    }
                    Some(clients)
                } else {
                    None
                };
                Ok(Some(Device {
                    id,
                    endpoint,
                    capture_clients,
                }))
            };
            inputs
                .add(device().with_context(|| format!("Could not enumerate capture endpoint {i}")));
        }
        Ok(inputs)
    }

    pub(crate) fn watch(&self, notify: super::Notify) -> Result<Watch> {
        let enumerator = self.enumerator.clone();
        let notification = ComObject::new(DeviceNotifications {
            notify: notify.clone(),
        });
        let notification_interface = notification.to_interface::<IMMNotificationClient>();
        // SAFETY: `notification` is kept alive in `Watch` until unregistered in `Watch::drop`.
        unsafe { enumerator.RegisterEndpointNotificationCallback(&notification_interface)? };

        let mut watch = Watch {
            enumerator,
            notify: notify.clone(),
            notification,
            endpoints: BTreeMap::new(),
            output: None,
            tracked_sessions: self.tracked_sessions.clone(),
            power: PowerObserver::new(notify.clone()).ok(),
            _session: SessionObserver::new(notify.clone()).ok(),
        };
        notify(if watch.power.is_some() {
            WatchEvent::PowerReady
        } else {
            WatchEvent::PowerLost
        });
        watch.refresh(self)?;
        notify(WatchEvent::Ready);
        Ok(watch)
    }

    fn output_endpoint(&self) -> Result<IAudioEndpointVolume> {
        // SAFETY: `self.enumerator` is a valid COM interface on this thread.
        unsafe {
            let device = self
                .enumerator
                .GetDefaultAudioEndpoint(eRender, eMultimedia)?;
            Ok(device.Activate(CLSCTX_ALL, None)?)
        }
    }

    pub(crate) fn output(&self) -> Result<Output> {
        let endpoint = self.output_endpoint()?;
        // SAFETY: `endpoint` is a valid `IAudioEndpointVolume` COM interface.
        unsafe {
            Ok(Output {
                volume: endpoint
                    .GetMasterVolumeLevelScalar()
                    .ok()
                    .and_then(volume_percent),
                muted: endpoint.GetMute().ok().map(BOOL::as_bool),
            })
        }
    }

    pub(crate) fn set_output(&self, command: OutputCommand) -> Result<()> {
        let endpoint = self.output_endpoint()?;
        // SAFETY: `endpoint` is a valid `IAudioEndpointVolume` and null event context is permitted.
        unsafe {
            match command {
                OutputCommand::Volume(value) => {
                    endpoint.SetMasterVolumeLevelScalar(value, ptr::null())?
                }
                OutputCommand::Mute(muted) => endpoint.SetMute(muted, ptr::null())?,
            }
        }
        Ok(())
    }
}

struct EndpointWatch {
    volume: IAudioEndpointVolume,
    volume_callback: IAudioEndpointVolumeCallback,
    manager: IAudioSessionManager2,
    session_callback: IAudioSessionNotification,
    sessions: HashMap<String, (IAudioSessionControl, IAudioSessionEvents)>,
    notify: super::Notify,
    pending_sessions: mpsc::Receiver<MarshaledSession>,
}

impl Drop for EndpointWatch {
    fn drop(&mut self) {
        // SAFETY: Unregisters callbacks previously registered on these live COM interfaces.
        unsafe {
            for (_, (session, callback)) in self.sessions.drain() {
                let _ = session.UnregisterAudioSessionNotification(&callback);
            }
            let _ = self
                .manager
                .UnregisterSessionNotification(&self.session_callback);
            let _ = self
                .volume
                .UnregisterControlChangeNotify(&self.volume_callback);
        }
    }
}

pub(crate) struct Watch {
    enumerator: IMMDeviceEnumerator,
    notify: super::Notify,
    notification: ComObject<DeviceNotifications>,
    endpoints: BTreeMap<String, EndpointWatch>,
    output: Option<OutputWatch>,
    tracked_sessions: TrackedSessions,
    power: Option<PowerObserver>,
    _session: Option<SessionObserver>,
}

struct OutputWatch(IAudioEndpointVolume, IAudioEndpointVolumeCallback);

impl Drop for OutputWatch {
    fn drop(&mut self) {
        // SAFETY: Unregisters the callback previously registered in `Watch::refresh`.
        let _ = unsafe { self.0.UnregisterControlChangeNotify(&self.1) };
    }
}

impl Watch {
    pub(crate) fn refresh(&mut self, audio: &Audio) -> Result<()> {
        self.output = audio.output_endpoint().ok().and_then(|output| {
            let callback = ComObject::new(EndpointNotifications {
                notify: {
                    let notify = self.notify.clone();
                    std::sync::Arc::new(move |_| notify(WatchEvent::Playback))
                },
            })
            .to_interface::<IAudioEndpointVolumeCallback>();
            // SAFETY: `callback` is kept alive in `OutputWatch` until unregistered in `Drop`.
            unsafe { output.RegisterControlChangeNotify(&callback) }.ok()?;
            Some(OutputWatch(output, callback))
        });
        // SAFETY: `self.enumerator` is a valid COM interface on this thread.
        let (collection, count) = unsafe {
            let collection = self
                .enumerator
                .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
            let count = collection.GetCount()?;
            (collection, count)
        };
        let mut desired = BTreeMap::new();
        for index in 0..count {
            // SAFETY: `index < count` and `GetId` returns a COM-allocated string freed by `take_co_string`.
            let (device, id) = unsafe {
                let device = collection.Item(index)?;
                let id = take_co_string(device.GetId()?)?;
                (device, id)
            };
            desired.insert(id, device);
        }

        for (id, device) in &desired {
            use std::collections::btree_map::Entry;
            let endpoint = match self.endpoints.entry(id.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => match register_endpoint(device, self.notify.clone()) {
                    Ok(endpoint) => entry.insert(endpoint),
                    Err(_) => {
                        self.tracked_sessions.borrow_mut().remove(id);
                        continue;
                    }
                },
            };
            match refresh_sessions(endpoint) {
                Ok(sessions) => {
                    self.tracked_sessions
                        .borrow_mut()
                        .insert(id.clone(), sessions);
                }
                Err(_) => {
                    self.tracked_sessions.borrow_mut().remove(id);
                }
            }
        }
        self.endpoints.retain(|id, _| desired.contains_key(id));
        self.tracked_sessions
            .borrow_mut()
            .retain(|id, _| desired.contains_key(id));
        Ok(())
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let callback = self.notification.to_interface::<IMMNotificationClient>();
        // SAFETY: Unregisters the callback previously registered in `Audio::watch`.
        unsafe {
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&callback);
        }
        self.endpoints.clear();
        self.tracked_sessions.borrow_mut().clear();
    }
}

fn register_endpoint(device: &IMMDevice, notify: super::Notify) -> Result<EndpointWatch> {
    // SAFETY: `device` is a valid `IMMDevice` COM interface.
    let (volume, manager): (IAudioEndpointVolume, IAudioSessionManager2) = unsafe {
        (
            device.Activate(CLSCTX_ALL, None)?,
            device.Activate(CLSCTX_ALL, None)?,
        )
    };
    let volume_callback = ComObject::new(EndpointNotifications {
        notify: notify.clone(),
    });
    let volume_interface = volume_callback.to_interface::<IAudioEndpointVolumeCallback>();
    // SAFETY: `volume_interface` is kept alive in `EndpointWatch` until unregistered in `Drop`.
    unsafe { volume.RegisterControlChangeNotify(&volume_interface)? };

    let (pending_sender, pending_sessions) = mpsc::sync_channel(64);
    let session_callback = ComObject::new(SessionNotifications {
        notify: notify.clone(),
        pending_sessions: pending_sender,
    });
    let session_interface = session_callback.to_interface::<IAudioSessionNotification>();
    // SAFETY: `session_interface` is kept alive in `EndpointWatch` until unregistered in `Drop`.
    if let Err(error) = unsafe { manager.RegisterSessionNotification(&session_interface) } {
        // SAFETY: Rolls back the volume callback registered above on error.
        unsafe {
            let _ = volume.UnregisterControlChangeNotify(&volume_interface);
        }
        return Err(error.into());
    }

    Ok(EndpointWatch {
        volume,
        volume_callback: volume_interface,
        manager,
        session_callback: session_interface,
        sessions: HashMap::new(),
        notify,
        pending_sessions,
    })
}

fn refresh_sessions(endpoint: &mut EndpointWatch) -> Result<Vec<IAudioSessionControl>> {
    // SAFETY: `endpoint.manager` is a valid COM interface.
    let (enumerator, count): (IAudioSessionEnumerator, i32) = unsafe {
        let enumerator = endpoint.manager.GetSessionEnumerator()?;
        let count = enumerator.GetCount()?;
        (enumerator, count)
    };
    let mut desired = HashMap::new();
    for index in 0..count {
        // SAFETY: `index < count` on the live session enumerator.
        if let Ok(session) = unsafe { enumerator.GetSession(index) }
            && let Some(id) = session_id(&session)
        {
            desired.insert(id, session);
        }
    }
    for marshaled in endpoint.pending_sessions.try_iter() {
        let session = marshaled.unmarshal()?;
        if let Some(id) = session_id(&session) {
            desired.insert(id, session);
        }
    }

    // The session enumerator can omit a session delivered by the callback.
    // Keep the registered instance until it expires or becomes unreadable.
    for (id, (session, _)) in &endpoint.sessions {
        // SAFETY: `session` is a live COM interface stored in `endpoint.sessions`.
        if unsafe { session.GetState() }.is_ok_and(|state| state != AudioSessionStateExpired) {
            desired.entry(id.clone()).or_insert_with(|| session.clone());
        }
    }
    for (id, session) in &desired {
        if endpoint.sessions.contains_key(id) {
            continue;
        }
        let callback = ComObject::new(SessionEvents {
            notify: endpoint.notify.clone(),
        });
        let callback_interface = callback.to_interface::<IAudioSessionEvents>();
        // SAFETY: `callback_interface` is kept alive in `endpoint.sessions` until unregistered.
        unsafe { session.RegisterAudioSessionNotification(&callback_interface)? };
        endpoint
            .sessions
            .insert(id.clone(), (session.clone(), callback_interface));
    }
    for id in endpoint
        .sessions
        .keys()
        .filter(|id| !desired.contains_key(*id))
        .cloned()
        .collect::<Vec<_>>()
    {
        if let Some((session, callback)) = endpoint.sessions.remove(&id) {
            // SAFETY: Unregisters the callback previously registered on `session`.
            unsafe {
                let _ = session.UnregisterAudioSessionNotification(&callback);
            }
        }
    }
    Ok(endpoint
        .sessions
        .values()
        .map(|(session, _)| session.clone())
        .collect())
}

fn session_id(session: &IAudioSessionControl) -> Option<String> {
    let session = session.cast::<IAudioSessionControl2>().ok()?;
    // SAFETY: `GetSessionInstanceIdentifier` returns a COM-allocated string freed by `take_co_string`.
    unsafe { take_co_string(session.GetSessionInstanceIdentifier().ok()?) }.ok()
}

#[implement(IAudioEndpointVolumeCallback)]
struct EndpointNotifications {
    notify: super::Notify,
}

impl ::windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolumeCallback_Impl
    for EndpointNotifications_Impl
{
    fn OnNotify(
        &self,
        _notification: *mut ::windows::Win32::Media::Audio::AUDIO_VOLUME_NOTIFICATION_DATA,
    ) -> ::windows::core::Result<()> {
        (self.notify)(super::WatchEvent::Changed);
        Ok(())
    }
}

#[implement(IAudioSessionNotification)]
struct SessionNotifications {
    notify: super::Notify,
    pending_sessions: mpsc::SyncSender<MarshaledSession>,
}

impl ::windows::Win32::Media::Audio::IAudioSessionNotification_Impl for SessionNotifications_Impl {
    fn OnSessionCreated(
        &self,
        session: Option<&IAudioSessionControl>,
    ) -> ::windows::core::Result<()> {
        let queued = session
            .and_then(|session| MarshaledSession::new(session).ok())
            .is_some_and(|session| self.pending_sessions.try_send(session).is_ok());
        (self.notify)(if queued {
            WatchEvent::Topology
        } else {
            WatchEvent::Failed
        });
        Ok(())
    }
}

struct MarshaledSession(*mut std::ffi::c_void);
// SAFETY: The stream pointer is COM's inter-thread marshaled token created by
// `CoMarshalInterThreadInterfaceInStream` and consumed once by `CoGetInterfaceAndReleaseStream`
// on the watcher thread.
unsafe impl Send for MarshaledSession {}

impl MarshaledSession {
    fn new(session: &IAudioSessionControl) -> ::windows::core::Result<Self> {
        // SAFETY: Marshals a valid `IAudioSessionControl` COM interface into a cross-thread stream.
        let stream =
            unsafe { CoMarshalInterThreadInterfaceInStream(&IAudioSessionControl::IID, session)? };
        Ok(Self(stream.into_raw()))
    }

    fn unmarshal(self) -> ::windows::core::Result<IAudioSessionControl> {
        // SAFETY: `self.0` is an owned `IStream` pointer from `CoMarshalInterThreadInterfaceInStream`;
        // `ManuallyDrop` + `forget(self)` ensure `CoGetInterfaceAndReleaseStream` releases it exactly once.
        let stream = ManuallyDrop::new(unsafe { IStream::from_raw(self.0) });
        std::mem::forget(self);
        // SAFETY: Consumes and releases the marshaled `IStream` on the target COM thread.
        unsafe { CoGetInterfaceAndReleaseStream::<_, IAudioSessionControl>(&*stream) }
    }
}

impl Drop for MarshaledSession {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Releases the unconsumed marshaled `IStream` pointer exactly once.
            unsafe {
                let stream = ManuallyDrop::new(IStream::from_raw(self.0));
                let _ = CoGetInterfaceAndReleaseStream::<_, IAudioSessionControl>(&*stream);
            }
        }
    }
}

#[implement(IAudioSessionEvents)]
struct SessionEvents {
    notify: super::Notify,
}

impl ::windows::Win32::Media::Audio::IAudioSessionEvents_Impl for SessionEvents_Impl {
    fn OnDisplayNameChanged(
        &self,
        _: &::windows::core::PCWSTR,
        _: *const ::windows::core::GUID,
    ) -> ::windows::core::Result<()> {
        Ok(())
    }
    fn OnIconPathChanged(
        &self,
        _: &::windows::core::PCWSTR,
        _: *const ::windows::core::GUID,
    ) -> ::windows::core::Result<()> {
        Ok(())
    }
    fn OnSimpleVolumeChanged(
        &self,
        _: f32,
        _: BOOL,
        _: *const ::windows::core::GUID,
    ) -> ::windows::core::Result<()> {
        Ok(())
    }
    fn OnChannelVolumeChanged(
        &self,
        _: u32,
        _: *const f32,
        _: u32,
        _: *const ::windows::core::GUID,
    ) -> ::windows::core::Result<()> {
        Ok(())
    }
    fn OnGroupingParamChanged(
        &self,
        _: *const ::windows::core::GUID,
        _: *const ::windows::core::GUID,
    ) -> ::windows::core::Result<()> {
        Ok(())
    }
    fn OnStateChanged(&self, _: AudioSessionState) -> ::windows::core::Result<()> {
        (self.notify)(super::WatchEvent::Topology);
        Ok(())
    }
    fn OnSessionDisconnected(
        &self,
        _: AudioSessionDisconnectReason,
    ) -> ::windows::core::Result<()> {
        (self.notify)(super::WatchEvent::Topology);
        Ok(())
    }
}

#[implement(IMMNotificationClient)]
struct DeviceNotifications {
    notify: super::Notify,
}

impl ::windows::Win32::Media::Audio::IMMNotificationClient_Impl for DeviceNotifications_Impl {
    fn OnDeviceStateChanged(
        &self,
        _: &::windows::core::PCWSTR,
        _: DEVICE_STATE,
    ) -> ::windows::core::Result<()> {
        (self.notify)(super::WatchEvent::Topology);
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &::windows::core::PCWSTR) -> ::windows::core::Result<()> {
        (self.notify)(super::WatchEvent::Topology);
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &::windows::core::PCWSTR) -> ::windows::core::Result<()> {
        (self.notify)(super::WatchEvent::Topology);
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _: &::windows::core::PCWSTR,
    ) -> ::windows::core::Result<()> {
        if flow == eCapture || (flow == eRender && role == eMultimedia) {
            (self.notify)(WatchEvent::Topology);
        }
        Ok(())
    }
    fn OnPropertyValueChanged(
        &self,
        _: &::windows::core::PCWSTR,
        _: &PROPERTYKEY,
    ) -> ::windows::core::Result<()> {
        Ok(())
    }
}

static NEXT_POWER_OBSERVER: AtomicUsize = AtomicUsize::new(1);
static POWER_OBSERVERS: Mutex<BTreeMap<usize, Notify>> = Mutex::new(BTreeMap::new());

struct PowerObserver {
    id: usize,
    handle: HPOWERNOTIFY,
}

impl PowerObserver {
    fn new(notify: Notify) -> Result<Self> {
        let id = NEXT_POWER_OBSERVER.fetch_add(1, Ordering::Relaxed);
        POWER_OBSERVERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, notify);
        let mut parameters = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(power_notification),
            Context: id as *mut std::ffi::c_void,
        };
        let mut handle = ptr::null_mut();
        // SAFETY: `parameters` and `handle` are valid pointers for the registration call;
        // `power_notification` only reads the numeric token from `Context`.
        let result = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                ::windows::Win32::Foundation::HANDLE(
                    (&mut parameters as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS).cast(),
                ),
                &mut handle,
            )
        }
        .ok();
        if let Err(error) = result {
            POWER_OBSERVERS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(error.into());
        }
        Ok(Self {
            id,
            handle: HPOWERNOTIFY(handle as isize),
        })
    }
}

impl Drop for PowerObserver {
    fn drop(&mut self) {
        POWER_OBSERVERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
        // SAFETY: `self.handle` was returned by `PowerRegisterSuspendResumeNotification`.
        let _ = unsafe { PowerUnregisterSuspendResumeNotification(self.handle) };
    }
}

unsafe extern "system" fn power_notification(
    context: *const std::ffi::c_void,
    kind: u32,
    _: *const std::ffi::c_void,
) -> u32 {
    let event = match kind {
        PBT_APMSUSPEND => WatchEvent::Suspended,
        PBT_APMRESUMEAUTOMATIC => WatchEvent::Resumed,
        _ => return 0,
    };
    // Carry only a token across the native boundary. A late notification after
    // unregistration cannot access the old watcher or the new generation.
    let notify = POWER_OBSERVERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(context as usize))
        .cloned();
    if let Some(notify) = notify {
        notify(event);
    }
    0
}

const WM_CLOSE_MSG: u32 = 0x0010;
const WM_DESTROY_MSG: u32 = 0x0002;
const WM_QUERYENDSESSION_MSG: u32 = 0x0011;
const WM_ENDSESSION_MSG: u32 = 0x0016;
const WM_WTSSESSION_CHANGE_MSG: u32 = 0x02B1;
const WTS_SESSION_LOGOFF_CODE: usize = 0x6;
const WTS_SESSION_LOCK_CODE: usize = 0x7;
const WTS_SESSION_UNLOCK_CODE: usize = 0x8;
const ENDSESSION_LOGOFF_FLAG: u32 = 0x8000_0000;

#[link(name = "wtsapi32")]
unsafe extern "system" {
    fn WTSRegisterSessionNotification(hwnd: HWND, flags: u32) -> BOOL;
    fn WTSUnRegisterSessionNotification(hwnd: HWND) -> BOOL;
}

thread_local! {
    static SESSION_NOTIFY: RefCell<Option<Notify>> = const { RefCell::new(None) };
}

unsafe extern "system" fn session_window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_QUERYENDSESSION_MSG => LRESULT(1),
        WM_ENDSESSION_MSG => {
            if wparam.0 != 0 && ((lparam.0 as u32) & ENDSESSION_LOGOFF_FLAG) != 0 {
                SESSION_NOTIFY.with(|cell| {
                    if let Some(notify) = cell.borrow().as_ref() {
                        notify(WatchEvent::LoggedOut);
                    }
                });
            }
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE_MSG => {
            let event = match wparam.0 {
                WTS_SESSION_LOGOFF_CODE => Some(WatchEvent::LoggedOut),
                WTS_SESSION_LOCK_CODE => Some(WatchEvent::SessionLocked),
                WTS_SESSION_UNLOCK_CODE => Some(WatchEvent::SessionUnlocked),
                _ => None,
            };
            if let Some(event) = event {
                SESSION_NOTIFY.with(|cell| {
                    if let Some(notify) = cell.borrow().as_ref() {
                        notify(event);
                    }
                });
            }
            LRESULT(0)
        }
        WM_CLOSE_MSG => {
            // SAFETY: `hwnd` is the observer window being closed on its owning thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY_MSG => {
            // SAFETY: Unregisters WTS notification and terminates this thread's message loop.
            unsafe {
                let _ = WTSUnRegisterSessionNotification(hwnd);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        // SAFETY: Forwards unhandled messages to Win32's default window procedure.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

struct SessionObserver {
    hwnd: isize,
    thread: Option<thread::JoinHandle<()>>,
}

impl SessionObserver {
    fn new(notify: Notify) -> Result<Self> {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("windows-session-observer".into())
            .spawn(move || {
                SESSION_NOTIFY.with(|cell| *cell.borrow_mut() = Some(notify));

                let class_name: Vec<u16> = "HexaAgentSessionWatcher\0".encode_utf16().collect();
                let class_pcwstr = PCWSTR(class_name.as_ptr());
                let wnd_class = WNDCLASSW {
                    lpfnWndProc: Some(session_window_proc),
                    lpszClassName: class_pcwstr,
                    ..Default::default()
                };
                // SAFETY: `wnd_class` references NUL-terminated `class_name` and a valid window proc.
                let atom = unsafe { RegisterClassW(&wnd_class) };

                // SAFETY: Creates a hidden popup window on this thread using the registered class.
                let hwnd = unsafe {
                    CreateWindowExW(
                        Default::default(),
                        class_pcwstr,
                        PCWSTR(ptr::null()),
                        WS_POPUP,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        None,
                        None,
                    )
                };

                let hwnd = match hwnd {
                    Ok(h) if !h.0.is_null() => h,
                    _ => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "Could not create session observer window"
                        )));
                        return;
                    }
                };

                // SAFETY: `hwnd` is a valid window owned by this thread; unregistered in `WM_DESTROY_MSG`.
                unsafe {
                    let _ = WTSRegisterSessionNotification(hwnd, 0);
                }

                if ready_tx.send(Ok(hwnd.0 as isize)).is_err() {
                    // SAFETY: Cleans up the window and class created on this thread.
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                        if atom != 0 {
                            let _ = UnregisterClassW(class_pcwstr, None);
                        }
                    }
                    return;
                }

                let mut msg = MSG::default();
                // SAFETY: Runs the Win32 message loop for this thread's window and unregisters its class on exit.
                unsafe {
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    if atom != 0 {
                        let _ = UnregisterClassW(class_pcwstr, None);
                    }
                }

                SESSION_NOTIFY.with(|cell| *cell.borrow_mut() = None);
            })?;

        let hwnd = ready_rx.recv().map_err(|e| anyhow::anyhow!("{e}"))??;
        Ok(Self {
            hwnd,
            thread: Some(thread),
        })
    }
}

impl Drop for SessionObserver {
    fn drop(&mut self) {
        // SAFETY: Posts `WM_CLOSE` to the observer window before joining its thread.
        unsafe {
            let _ = PostMessageW(
                HWND(self.hwnd as *mut std::ffi::c_void),
                WM_CLOSE_MSG,
                WPARAM(0),
                LPARAM(0),
            );
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
struct Device {
    id: String,
    endpoint: IAudioEndpointVolume,
    capture_clients: Option<Vec<Option<String>>>,
}

fn capture_sessions(device: &IMMDevice) -> ::windows::core::Result<Vec<IAudioSessionControl>> {
    // SAFETY: `device` is a valid `IMMDevice` COM interface.
    let (sessions, count) = unsafe {
        let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
        let sessions = manager.GetSessionEnumerator()?;
        let count = sessions.GetCount()?;
        (sessions, count)
    };
    let mut list = Vec::new();
    for i in 0..count {
        // SAFETY: `i < count` on the live session enumerator.
        if let Ok(session) = unsafe { sessions.GetSession(i) } {
            list.push(session);
        }
    }
    Ok(list)
}

fn active_session_client(session: &IAudioSessionControl) -> Option<Option<String>> {
    // SAFETY: `session` is a valid `IAudioSessionControl` COM interface.
    if unsafe { session.GetState() }.ok()? != AudioSessionStateActive {
        return None;
    }
    let Ok(session2) = session.cast::<IAudioSessionControl2>() else {
        return Some(None);
    };
    // SAFETY: `session2` is a valid `IAudioSessionControl2` COM interface.
    if unsafe { session2.IsSystemSoundsSession() } == HRESULT(0) {
        return None;
    }
    // SAFETY: `session2` is a valid `IAudioSessionControl2` COM interface.
    let pid = unsafe { session2.GetProcessId() }.ok();
    match pid {
        Some(0) => None,
        Some(pid) => live_process_name(pid),
        None => Some(None),
    }
}

fn live_process_name(pid: u32) -> Option<Option<String>> {
    const STILL_ACTIVE: u32 = 259;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    // SAFETY: Opens a limited-information handle to `pid`; closed before returning.
    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => handle,
        Err(err) => {
            return if err.code() == HRESULT::from_win32(ERROR_INVALID_PARAMETER as u32) {
                None
            } else {
                Some(None)
            };
        }
    };
    let mut exit_code = 0u32;
    // SAFETY: `handle` is an owned process handle and `exit_code` is a valid out-pointer.
    let exited =
        unsafe { GetExitCodeProcess(handle, &mut exit_code) }.is_ok() && exit_code != STILL_ACTIVE;
    if exited {
        // SAFETY: Closes the owned process handle opened above.
        let _ = unsafe { CloseHandle(handle) };
        return None;
    }
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    // SAFETY: `handle` is an owned process handle and `path` has `len` writable UTF-16 code units.
    let result = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )
    };
    // SAFETY: Closes the owned process handle opened above.
    let _ = unsafe { CloseHandle(handle) };
    if result.is_err() {
        return Some(None);
    }
    let path = String::from_utf16_lossy(&path[..len as usize]);
    let name = std::path::Path::new(&path)
        .file_stem()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty());
    Some(name)
}

impl Input for Device {
    fn id(&self) -> &str {
        &self.id
    }
    fn capture_clients(&self) -> Option<&[Option<String>]> {
        self.capture_clients.as_deref()
    }
    fn read(&self) -> Result<Snapshot> {
        // SAFETY: `self.endpoint` is a valid `IAudioEndpointVolume` COM interface.
        let muted = unsafe { self.endpoint.GetMute()? }.as_bool();
        Ok(vec![Control {
            selector: 0,
            element: 0,
            value: if muted { 1.0 } else { 0.0 },
            mute_flag: true,
        }])
    }
    fn write(&self, c: &Control) -> Result<()> {
        // SAFETY: `self.endpoint` is a valid `IAudioEndpointVolume` and null event context is permitted.
        unsafe {
            self.endpoint
                .SetMute(BOOL::from(c.value != 0.0), ptr::null())?;
        }
        Ok(())
    }
}
