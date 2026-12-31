use super::{Control, Input, Notify, Output, OutputCommand, Snapshot, WatchEvent, volume_percent};
use anyhow::{Context, Result, anyhow, bail};
use block2::{Block, RcBlock};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{c_char, c_void},
    mem::{MaybeUninit, size_of},
    path::Path,
    ptr,
    sync::atomic::{AtomicU32, Ordering},
};

const fn cc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}
const GLOBAL: u32 = cc(b"glob");
const INPUT: u32 = cc(b"inpt");
const OUTPUT: u32 = cc(b"outp");
const DEVICES: u32 = cc(b"dev#");
const DEFAULT_INPUT: u32 = cc(b"dIn ");
const DEFAULT_OUTPUT: u32 = cc(b"dOut");
const SERVICE_RESTARTED: u32 = cc(b"srst");
const UID: u32 = cc(b"uid ");
const STREAMS: u32 = cc(b"stm#");
const STREAM_CONFIG: u32 = cc(b"slay");
const TRANSPORT_TYPE: u32 = cc(b"tran");
const TRANSPORT_AGGREGATE: u32 = cc(b"grup");
const TRANSPORT_VIRTUAL: u32 = cc(b"virt");
const MUTE: u32 = cc(b"mute");
const GAIN: u32 = cc(b"volm");
const VIRTUAL_VOLUME: u32 = cc(b"vmvc");
const PROCESSES: u32 = cc(b"prs#");
const PROCESS_PID: u32 = cc(b"ppid");
const PROCESS_BUNDLE: u32 = cc(b"pbid");
const PROCESS_INPUT_RUNNING: u32 = cc(b"piri");
const PROCESS_OUTPUT_RUNNING: u32 = cc(b"piro");
const PROCESS_DEVICES: u32 = cc(b"pdv#");
const DEVICE_RUNNING: u32 = cc(b"gone");
const SYSTEM: u32 = 1;
#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}
#[repr(C)]
struct Buffer {
    channels: u32,
    byte_size: u32,
    data: *mut c_void,
}
#[repr(C)]
struct BufferList {
    count: u32,
    first: Buffer,
}
#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectHasProperty(id: u32, addr: *const Address) -> u8;
    fn AudioObjectIsPropertySettable(id: u32, addr: *const Address, yes: *mut u8) -> i32;
    fn AudioObjectGetPropertyDataSize(
        id: u32,
        addr: *const Address,
        qsize: u32,
        q: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        id: u32,
        addr: *const Address,
        qsize: u32,
        q: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        id: u32,
        addr: *const Address,
        qsize: u32,
        q: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
    fn AudioObjectAddPropertyListenerBlock(
        id: u32,
        addr: *const Address,
        queue: *mut c_void,
        callback: *const PropertyBlock,
    ) -> i32;
    fn AudioObjectRemovePropertyListenerBlock(
        id: u32,
        addr: *const Address,
        queue: *mut c_void,
        callback: *const PropertyBlock,
    ) -> i32;
}
unsafe extern "C" {
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringGetLength(s: *const c_void) -> isize;
    fn CFStringGetMaximumSizeForEncoding(n: isize, encoding: u32) -> isize;
    fn CFStringGetCString(s: *const c_void, buf: *mut c_char, cap: isize, encoding: u32) -> u8;
    fn CFRelease(s: *const c_void);
}
fn addr(selector: u32, scope: u32, element: u32) -> Address {
    Address {
        selector,
        scope,
        element,
    }
}
fn check(status: i32) -> Result<()> {
    if status == 0 {
        Ok(())
    } else {
        bail!("Core Audio OSStatus {status}")
    }
}
fn size(id: u32, a: &Address) -> Result<u32> {
    let mut n = 0;
    // SAFETY: `a` and `n` are valid pointers for the duration of the Core Audio call.
    check(unsafe { AudioObjectGetPropertyDataSize(id, a, 0, ptr::null(), &mut n) })?;
    Ok(n)
}
fn get<T: Copy>(id: u32, a: &Address) -> Result<T> {
    let mut n = size_of::<T>() as u32;
    let mut val = MaybeUninit::<T>::uninit();
    // SAFETY: `val` is properly aligned and sized for `n` bytes of `T`.
    check(unsafe {
        AudioObjectGetPropertyData(id, a, 0, ptr::null(), &mut n, val.as_mut_ptr().cast())
    })?;
    if n != size_of::<T>() as u32 {
        bail!("Unexpected property size")
    }
    // SAFETY: Core Audio wrote `size_of::<T>()` bytes into `val` and returned status 0.
    Ok(unsafe { val.assume_init() })
}
fn set<T>(id: u32, a: &Address, val: &T) -> Result<()> {
    // SAFETY: `val` is readable for `size_of::<T>()` bytes for the duration of the call.
    check(unsafe {
        AudioObjectSetPropertyData(
            id,
            a,
            0,
            ptr::null(),
            size_of::<T>() as u32,
            (val as *const T).cast(),
        )
    })
}
fn writable(id: u32, a: &Address) -> bool {
    let mut yes = 0;
    // SAFETY: `a` and `yes` are valid pointers for the Core Audio queries.
    unsafe {
        AudioObjectHasProperty(id, a) != 0
            && AudioObjectIsPropertySettable(id, a, &mut yes) == 0
            && yes != 0
    }
}
fn ids(id: u32, a: &Address) -> Result<Vec<u32>> {
    let mut n = size(id, a)?;
    if n == 0 {
        return Ok(vec![]);
    }
    if n % 4 != 0 {
        bail!("Invalid ID list size")
    }
    let mut result = vec![0u32; n as usize / 4];
    // SAFETY: `result` has `n` bytes of writable `u32` storage.
    check(unsafe {
        AudioObjectGetPropertyData(id, a, 0, ptr::null(), &mut n, result.as_mut_ptr().cast())
    })?;
    result.truncate(n as usize / 4);
    Ok(result)
}
fn property_string(id: u32, selector: u32) -> Result<String> {
    let s = get::<*const c_void>(id, &addr(selector, GLOBAL, 0))?;
    if s.is_null() {
        bail!("Missing Core Audio property string")
    }
    let result = (|| {
        // SAFETY: `s` is a non-null CFStringRef returned by Core Audio.
        let cap = unsafe { CFStringGetMaximumSizeForEncoding(CFStringGetLength(s), 0x08000100) };
        if !(0..=65536).contains(&cap) {
            bail!("Invalid Core Audio property string length")
        }
        let mut bytes = vec![0u8; cap as usize + 1];
        // SAFETY: `s` is a valid CFStringRef and `bytes` has length `cap + 1`.
        let ok = unsafe {
            CFStringGetCString(
                s,
                bytes.as_mut_ptr().cast(),
                bytes.len() as isize,
                0x08000100,
            )
        };
        if ok == 0 {
            bail!("Cannot decode Core Audio property string")
        }
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Ok(String::from_utf8(bytes[..end].to_vec())?)
    })();
    // SAFETY: Core Audio transfers ownership (+1 retain) of the returned CFStringRef.
    unsafe {
        CFRelease(s);
    }
    result
}
fn channels(id: u32, scope: u32) -> Result<u32> {
    let a = addr(STREAM_CONFIG, scope, 0);
    let mut n = size(id, &a)?;
    if n < 4 {
        return Ok(0);
    }
    let mut buf = vec![0u64; (n as usize).div_ceil(8)];
    // SAFETY: `buf` is 8-byte aligned and holds at least `n` bytes.
    check(unsafe {
        AudioObjectGetPropertyData(id, &a, 0, ptr::null(), &mut n, buf.as_mut_ptr().cast())
    })?;
    // SAFETY: `n >= 4` and `buf` is 8-byte aligned, so reading the leading `u32` count is valid.
    let count = unsafe { *buf.as_ptr().cast::<u32>() } as usize;
    if count == 0 {
        return Ok(0);
    }
    let offset = std::mem::offset_of!(BufferList, first);
    if offset + count.saturating_mul(size_of::<Buffer>()) > n as usize {
        bail!("Invalid stream configuration")
    }
    // SAFETY: `offset + count * size_of::<Buffer>() <= n`, and `buf` is 8-byte aligned.
    let first = unsafe { (buf.as_ptr().cast::<u8>().add(offset)).cast::<Buffer>() };
    // SAFETY: Each index `0..count` is within the bounds checked above.
    Ok((0..count)
        .map(|i| unsafe { (*first.add(i)).channels })
        .sum())
}

fn has_streams(id: u32, scope: u32) -> Result<bool> {
    let streams = addr(STREAMS, scope, 0);
    // SAFETY: `streams` is a valid property address for the duration of the call.
    if unsafe { AudioObjectHasProperty(id, &streams) } == 0 {
        return Ok(false);
    }
    Ok(!ids(id, &streams)?.is_empty())
}

fn is_ignored_input_transport(transport: u32, has_output: bool) -> bool {
    transport == TRANSPORT_AGGREGATE || (transport == TRANSPORT_VIRTUAL && has_output)
}

fn is_virtual_loopback_or_aggregate(id: u32) -> bool {
    let Ok(transport) = get::<u32>(id, &addr(TRANSPORT_TYPE, GLOBAL, 0)) else {
        return false;
    };
    let has_output = transport == TRANSPORT_VIRTUAL && has_streams(id, OUTPUT).unwrap_or(false);
    is_ignored_input_transport(transport, has_output)
}

fn default_output() -> Result<u32> {
    let id = get(SYSTEM, &addr(DEFAULT_OUTPUT, GLOBAL, 0))?;
    anyhow::ensure!(id != 0, "No default Core Audio output");
    Ok(id)
}

fn output_volume(id: u32) -> Option<Address> {
    [VIRTUAL_VOLUME, GAIN]
        .map(|selector| addr(selector, OUTPUT, 0))
        .into_iter()
        .find(|property| writable(id, property))
}

fn output_mute(id: u32) -> Vec<Address> {
    let master = addr(MUTE, OUTPUT, 0);
    if writable(id, &master) {
        return vec![master];
    }
    let channels: Vec<_> = (1..=channels(id, OUTPUT).unwrap_or(0))
        .map(|element| addr(MUTE, OUTPUT, element))
        .collect();
    if channels.iter().all(|property| writable(id, property)) {
        channels
    } else {
        Vec::new()
    }
}

pub struct Audio;
impl Audio {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }

    pub(crate) fn output(&self) -> Result<Output> {
        let id = default_output()?;
        let volume = output_volume(id)
            .and_then(|property| get(id, &property).ok())
            .and_then(volume_percent);
        let controls = output_mute(id);
        let muted = (!controls.is_empty())
            .then(|| {
                controls.iter().try_fold(true, |muted, property| {
                    let value = get::<u32>(id, property)?;
                    Ok::<_, anyhow::Error>(muted && value != 0)
                })
            })
            .and_then(Result::ok);
        Ok(Output { volume, muted })
    }

    pub(crate) fn set_output(&self, command: OutputCommand) -> Result<()> {
        let id = default_output()?;
        match command {
            OutputCommand::Volume(value) => {
                let property = output_volume(id).context("This output has no writable volume")?;
                set(id, &property, &value)?;
            }
            OutputCommand::Mute(muted) => {
                let controls = output_mute(id);
                anyhow::ensure!(!controls.is_empty(), "This output has no writable mute");
                for property in controls {
                    set(id, &property, &u32::from(muted))?;
                }
            }
        }
        Ok(())
    }
    pub fn inputs(&self) -> Result<super::Inputs> {
        let mut inputs = super::Inputs::default();
        let devices = ids(SYSTEM, &addr(DEVICES, GLOBAL, 0))?;
        let mut capturing = capturing_devices().ok();
        for id in devices {
            let mut device = || -> Result<Option<Device>> {
                // Skip outputs and virtual loopback/aggregate devices (e.g. BlackHole).
                // If this endpoint disappears, keep processing the rest.
                if !has_streams(id, INPUT)? || is_virtual_loopback_or_aggregate(id) {
                    return Ok(None);
                }
                Ok(Some(Device {
                    id,
                    uid: property_string(id, UID)?,
                    capture_clients: capturing
                        .as_mut()
                        .map(|clients| clients.remove(&id).unwrap_or_default()),
                }))
            };
            inputs
                .add(device().with_context(|| format!("Could not enumerate audio endpoint {id}")));
        }
        Ok(inputs)
    }

    pub(crate) fn watch(&self, notify: Notify) -> Result<Watch> {
        let mut watch = Watch {
            // SAFETY: dispatch_get_global_queue(0, 0) returns the default global concurrent queue.
            // Core Audio retains the block and dispatches these properties off the IO thread.
            queue: unsafe { dispatch_get_global_queue(0, 0) },
            changed: property_block(notify.clone(), WatchEvent::Changed),
            topology: property_block(notify.clone(), WatchEvent::Topology),
            failed: property_block(notify.clone(), WatchEvent::Failed),
            listeners: BTreeSet::new(),
            _power: PowerObserver::new(notify.clone()),
        };
        // Start topology notifications before enumerating the devices and processes.
        for key in system_listeners() {
            watch.add(key)?;
        }
        watch.refresh(self)?;
        notify(WatchEvent::PowerReady);
        notify(WatchEvent::Ready);
        Ok(watch)
    }
}

type PropertyBlock = Block<dyn Fn(u32, *const c_void)>;

fn property_block(notify: Notify, event: WatchEvent) -> RcBlock<dyn Fn(u32, *const c_void)> {
    RcBlock::new(move |_count: u32, _addresses: *const c_void| notify(event))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ListenerKey(u32, u32, u32, u32);

impl ListenerKey {
    fn exists(self) -> bool {
        // SAFETY: The temporary property address is valid for the duration of the call.
        unsafe { AudioObjectHasProperty(self.0, &addr(self.1, self.2, self.3)) != 0 }
    }
}

fn system_listeners() -> impl Iterator<Item = ListenerKey> {
    [DEVICES, DEFAULT_INPUT, PROCESSES, SERVICE_RESTARTED]
        .into_iter()
        .map(|selector| ListenerKey(SYSTEM, selector, GLOBAL, 0))
        .filter(|key| key.exists())
}

pub(crate) struct Watch {
    queue: *mut c_void,
    changed: RcBlock<dyn Fn(u32, *const c_void)>,
    topology: RcBlock<dyn Fn(u32, *const c_void)>,
    failed: RcBlock<dyn Fn(u32, *const c_void)>,
    listeners: BTreeSet<ListenerKey>,
    _power: PowerObserver,
}

impl Watch {
    fn block(&self, key: ListenerKey) -> *const PropertyBlock {
        match key.1 {
            SERVICE_RESTARTED => &*self.failed,
            DEVICES | DEFAULT_INPUT | PROCESSES | STREAMS | STREAM_CONFIG => &*self.topology,
            _ => &*self.changed,
        }
    }

    fn add(&mut self, key: ListenerKey) -> Result<()> {
        // SAFETY: `self.queue` is a global dispatch queue and the listener block is retained by `self` and Core Audio.
        let status = unsafe {
            AudioObjectAddPropertyListenerBlock(
                key.0,
                &addr(key.1, key.2, key.3),
                self.queue,
                self.block(key),
            )
        };
        check(status).with_context(|| format!("Could not observe Core Audio property {key:?}"))?;
        self.listeners.insert(key);
        Ok(())
    }

    fn remove(&self, key: ListenerKey) -> Result<()> {
        // SAFETY: Removes the exact queue and block previously registered in `add`.
        let status = unsafe {
            AudioObjectRemovePropertyListenerBlock(
                key.0,
                &addr(key.1, key.2, key.3),
                self.queue,
                self.block(key),
            )
        };
        if matches!(status as u32, BAD_OBJECT | UNKNOWN_PROPERTY) {
            return Ok(());
        }
        check(status).with_context(|| format!("Could not remove Core Audio listener {key:?}"))
    }

    pub(crate) fn refresh(&mut self, _audio: &Audio) -> Result<()> {
        let mut desired: BTreeSet<_> = system_listeners().collect();
        let mut add = |object, selector, scope, element| {
            let key = ListenerKey(object, selector, scope, element);
            if key.exists() {
                desired.insert(key);
            }
        };
        for device in ids(SYSTEM, &addr(DEVICES, GLOBAL, 0))? {
            if is_virtual_loopback_or_aggregate(device) {
                continue;
            }
            add(device, DEVICE_RUNNING, GLOBAL, 0);
            add(device, STREAMS, INPUT, 0);
            add(device, STREAM_CONFIG, INPUT, 0);
            add(device, MUTE, INPUT, 0);
            add(device, GAIN, INPUT, 0);
            if let Ok(n) = channels(device, INPUT) {
                for element in 1..=n {
                    add(device, MUTE, INPUT, element);
                    add(device, GAIN, INPUT, element);
                }
            }
        }
        if ListenerKey(SYSTEM, PROCESSES, GLOBAL, 0).exists() {
            for process in ids(SYSTEM, &addr(PROCESSES, GLOBAL, 0))? {
                add(process, PROCESS_INPUT_RUNNING, GLOBAL, 0);
                add(process, PROCESS_DEVICES, INPUT, 0);
            }
        }
        for key in desired
            .difference(&self.listeners)
            .copied()
            .collect::<Vec<_>>()
        {
            if matches!(key.1, PROCESS_INPUT_RUNNING | PROCESS_DEVICES) {
                // Processes can exit mid-refresh.
                let _ = self.add(key);
            } else {
                self.add(key)?;
            }
        }
        for key in self
            .listeners
            .difference(&desired)
            .copied()
            .collect::<Vec<_>>()
        {
            self.remove(key)?;
            self.listeners.remove(&key);
        }
        Ok(())
    }
}

const BAD_OBJECT: u32 = cc(b"!obj");
const UNKNOWN_PROPERTY: u32 = cc(b"who?");

impl Drop for Watch {
    fn drop(&mut self) {
        for key in &self.listeners {
            let _ = self.remove(*key);
        }
    }
}

const K_IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xE000_0270;
const K_IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xE000_0280;
const K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0xE000_0300;

type IoServiceInterestCallback = extern "C" fn(*mut c_void, u32, u32, *mut c_void);

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IORegisterForSystemPower(
        refcon: *mut c_void,
        the_port_ref: *mut *mut c_void,
        callback: IoServiceInterestCallback,
        notifier: *mut u32,
    ) -> u32;
    fn IOAllowPowerChange(kernel_port: u32, notification_id: isize) -> i32;
    fn IODeregisterForSystemPower(notifier: *mut u32) -> i32;
    fn IONotificationPortSetDispatchQueue(notify: *mut c_void, queue: *mut c_void);
    fn IONotificationPortDestroy(notify: *mut c_void);
    fn IOServiceClose(connect: u32) -> i32;
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_sync_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
    fn dispatch_release(object: *mut c_void);
}

struct PowerContext {
    root_port: AtomicU32,
    notify: Notify,
}

fn power_event_for_message(message_type: u32) -> Option<WatchEvent> {
    match message_type {
        K_IO_MESSAGE_SYSTEM_WILL_SLEEP => Some(WatchEvent::Suspended),
        K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON => Some(WatchEvent::Resumed),
        _ => None,
    }
}

extern "C" fn power_callback(
    refcon: *mut c_void,
    _service: u32,
    message_type: u32,
    message_argument: *mut c_void,
) {
    if refcon.is_null() {
        return;
    }
    // SAFETY: `refcon` points to the live `PowerContext` owned by `PowerObserver` until after
    // `IODeregisterForSystemPower` and the serial queue barrier in `Drop`.
    let ctx = unsafe { &*(refcon as *const PowerContext) };
    if let Some(event) = power_event_for_message(message_type) {
        (ctx.notify)(event);
    }
    if matches!(
        message_type,
        K_IO_MESSAGE_CAN_SYSTEM_SLEEP | K_IO_MESSAGE_SYSTEM_WILL_SLEEP
    ) {
        let port = ctx.root_port.load(Ordering::Acquire);
        if port != 0 {
            // SAFETY: `port` is the active IOKit power domain connection; acknowledging allows sleep.
            unsafe {
                IOAllowPowerChange(port, message_argument as isize);
            }
        }
    }
}

extern "C" fn noop_barrier(_: *mut c_void) {}

/// IOKit sleep/wake observer (avoids initializing AppKit `NSWorkspace` in a headless plugin).
struct PowerObserver {
    inner: Option<PowerObserverInner>,
}

struct PowerObserverInner {
    root_port: u32,
    notify_port: *mut c_void,
    notifier: u32,
    queue: *mut c_void,
    ctx: *mut PowerContext,
}

// SAFETY: `PowerObserverInner` handles are only touched in `new` and `Drop`.
unsafe impl Send for PowerObserverInner {}

impl PowerObserver {
    fn new(notify: Notify) -> Self {
        let ctx = Box::into_raw(Box::new(PowerContext {
            root_port: AtomicU32::new(0),
            notify,
        }));
        let mut notify_port: *mut c_void = ptr::null_mut();
        let mut notifier: u32 = 0;
        // SAFETY: `ctx`, `notify_port`, and `notifier` are valid pointers; `power_callback` matches IOKit ABI.
        let root_port = unsafe {
            IORegisterForSystemPower(
                ctx.cast::<c_void>(),
                &mut notify_port,
                power_callback,
                &mut notifier,
            )
        };
        if root_port == 0 || notify_port.is_null() {
            // SAFETY: Registration failed so IOKit holds no reference to `ctx`.
            unsafe { drop(Box::from_raw(ctx)) };
            return Self { inner: None };
        }
        // SAFETY: `ctx` is live and no callbacks can fire until `IONotificationPortSetDispatchQueue`.
        unsafe { (*ctx).root_port.store(root_port, Ordering::Release) };
        // SAFETY: Static NUL-terminated label; NULL attr creates a serial queue.
        let queue = unsafe {
            dispatch_queue_create(c"com.hexatech.hexa-mic-privacy.power".as_ptr(), ptr::null())
        };
        if queue.is_null() {
            // SAFETY: Tear down IOKit registration before freeing `ctx`.
            unsafe {
                IODeregisterForSystemPower(&mut notifier);
                IONotificationPortDestroy(notify_port);
                IOServiceClose(root_port);
                drop(Box::from_raw(ctx));
            }
            return Self { inner: None };
        }
        // SAFETY: `notify_port` and `queue` are valid; IOKit delivers power messages on `queue`.
        unsafe { IONotificationPortSetDispatchQueue(notify_port, queue) };
        Self {
            inner: Some(PowerObserverInner {
                root_port,
                notify_port,
                notifier,
                queue,
                ctx,
            }),
        }
    }
}

impl Drop for PowerObserver {
    fn drop(&mut self) {
        if let Some(mut inner) = self.inner.take() {
            // SAFETY: Deregister and destroy notification port, drain any in-flight callback on
            // the serial queue, then release queue and `PowerContext`.
            unsafe {
                IODeregisterForSystemPower(&mut inner.notifier);
                IONotificationPortDestroy(inner.notify_port);
                IOServiceClose(inner.root_port);
                dispatch_sync_f(inner.queue, ptr::null_mut(), noop_barrier);
                dispatch_release(inner.queue);
                drop(Box::from_raw(inner.ctx));
            }
        }
    }
}

fn capturing_devices() -> Result<BTreeMap<u32, Vec<Option<String>>>> {
    // Available on macOS 14.2 and later. Processes can exit during enumeration.
    let processes = ids(SYSTEM, &addr(PROCESSES, GLOBAL, 0))?;
    let mut devices = BTreeMap::<_, Vec<_>>::new();
    for process in processes {
        if !matches!(
            get::<u32>(process, &addr(PROCESS_INPUT_RUNNING, GLOBAL, 0)),
            Ok(1)
        ) {
            continue;
        }
        let Ok(inputs) = ids(process, &addr(PROCESS_DEVICES, INPUT, 0)) else {
            continue;
        };
        if inputs.is_empty() {
            continue;
        }
        let pid = get::<i32>(process, &addr(PROCESS_PID, GLOBAL, 0)).ok();
        if pid.is_some_and(|pid| pid <= 0 || !process_alive(pid)) {
            continue;
        }
        let path = pid.and_then(process_path);
        // These daemons manage audio routes, including hands-free headset I/O.
        if path.as_deref().is_some_and(|path| {
            matches!(
                path,
                "/usr/sbin/coreaudiod" | "/usr/sbin/bluetoothaudiod" | "/usr/libexec/audiomxd"
            )
        }) {
            continue;
        }
        let name = path
            .as_deref()
            .and_then(application_name)
            .or_else(|| property_string(process, PROCESS_BUNDLE).ok())
            .filter(|name| !name.trim().is_empty());
        for input in inputs {
            if matches!(get::<u32>(input, &addr(DEVICE_RUNNING, GLOBAL, 0)), Ok(0)) {
                continue;
            }
            devices.entry(input).or_default().push(name.clone());
        }
    }
    Ok(devices)
}

fn process_alive(pid: i32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: Signal 0 only checks process existence without delivering a signal.
    if unsafe { kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(3) // ESRCH
}

fn process_path(pid: i32) -> Option<String> {
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_pidpath(pid: i32, buffer: *mut c_void, size: u32) -> i32;
    }
    let mut path = [0u8; 4096];
    // SAFETY: `path` is a writable 4096-byte buffer matching `path.len()`.
    let size = unsafe { proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    if size <= 0 {
        return None;
    }
    let path = std::ffi::CStr::from_bytes_until_nul(&path).ok()?;
    Some(path.to_string_lossy().into_owned())
}

fn application_name(path: &str) -> Option<String> {
    let path = Path::new(path);
    // Audio may be opened by an Electron helper nested inside the main app.
    let app = path
        .ancestors()
        .filter(|part| part.extension().is_some_and(|ext| ext == "app"))
        .last();
    let name = match app {
        Some(bundle) => bundle.file_stem(),
        None => path.file_name(),
    };
    name.map(|name| name.to_string_lossy().into_owned())
}

struct Device {
    id: u32,
    uid: String,
    capture_clients: Option<Vec<Option<String>>>,
}
impl Device {
    fn control(&self, selector: u32, element: u32) -> Result<Control> {
        let a = addr(selector, INPUT, element);
        if !writable(self.id, &a) {
            return Err(anyhow!("Control unavailable"));
        }
        let value = if selector == MUTE {
            get::<u32>(self.id, &a)? as f32
        } else {
            get::<f32>(self.id, &a)?
        };
        if !value.is_finite() {
            bail!("Invalid gain")
        }
        Ok(Control {
            selector,
            element,
            value,
            mute_flag: selector == MUTE,
        })
    }
}
impl Input for Device {
    fn id(&self) -> &str {
        &self.uid
    }
    fn capture_clients(&self) -> Option<&[Option<String>]> {
        self.capture_clients.as_deref()
    }
    fn read(&self) -> Result<Snapshot> {
        // Prefer native mute; gain zero is a fallback, not hardware isolation.
        if let Ok(c) = self.control(MUTE, 0) {
            return Ok(vec![c]);
        }
        if let Ok(c) = self.control(GAIN, 0) {
            return Ok(vec![c]);
        }
        let n = channels(self.id, INPUT)?;
        if !(1..=256).contains(&n) {
            bail!("Unsupported input channel count")
        }
        let mut controls = Vec::new();
        for ch in 1..=n {
            controls.push(self.control(MUTE, ch).or_else(|_| self.control(GAIN, ch))?);
        }
        Ok(controls)
    }
    fn write(&self, c: &Control) -> Result<()> {
        let a = addr(c.selector, INPUT, c.element);
        if c.mute_flag {
            set(self.id, &a, &(if c.value != 0.0 { 1u32 } else { 0u32 }))
        } else {
            set(self.id, &a, &c.value)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iokit_power_messages_map_to_suspend_and_resume() {
        assert_eq!(
            power_event_for_message(K_IO_MESSAGE_SYSTEM_WILL_SLEEP),
            Some(WatchEvent::Suspended)
        );
        assert_eq!(
            power_event_for_message(K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON),
            Some(WatchEvent::Resumed)
        );
        assert_eq!(power_event_for_message(K_IO_MESSAGE_CAN_SYSTEM_SLEEP), None);
    }

    #[test]
    fn capture_uses_the_main_app_name_for_nested_helpers() {
        assert_eq!(
            application_name("/Applications/Discord.app/Contents/Frameworks/Discord Helper (Renderer).app/Contents/MacOS/Discord Helper (Renderer)").as_deref(),
            Some("Discord")
        );
        assert_eq!(
            application_name("/usr/bin/recorder").as_deref(),
            Some("recorder")
        );
    }

    #[test]
    fn virtual_loopback_and_aggregate_devices_are_excluded_from_inputs() {
        assert!(is_ignored_input_transport(TRANSPORT_VIRTUAL, true));
        assert!(is_ignored_input_transport(TRANSPORT_AGGREGATE, false));
        assert!(is_ignored_input_transport(TRANSPORT_AGGREGATE, true));
        assert!(!is_ignored_input_transport(TRANSPORT_VIRTUAL, false));
        assert!(!is_ignored_input_transport(cc(b"bltn"), false));
        assert!(!is_ignored_input_transport(cc(b"usb "), true));
        assert!(!is_ignored_input_transport(cc(b"blue"), true));
    }

    #[test]
    fn live_inputs_exclude_virtual_loopback_and_aggregate_devices() -> Result<()> {
        let inputs = Audio::new()?.inputs()?;
        let ignored_uids: BTreeSet<String> = ids(SYSTEM, &addr(DEVICES, GLOBAL, 0))?
            .into_iter()
            .filter(|&id| is_virtual_loopback_or_aggregate(id))
            .filter_map(|id| property_string(id, UID).ok())
            .collect();
        for device in &inputs.devices {
            assert!(
                !ignored_uids.contains(device.id()),
                "ignored device {} appeared in inputs",
                device.id()
            );
        }
        Ok(())
    }
}
