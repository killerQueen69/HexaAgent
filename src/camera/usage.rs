//! Read capture status without opening a camera stream.
use block2::{Block, RcBlock};
use std::{collections::BTreeSet, ffi::c_void, mem::size_of_val, ptr, sync::mpsc};

use crate::agent::Message;

#[repr(C)]
struct Property {
    selector: u32,
    scope: u32,
    element: u32,
}

impl Property {
    const fn new(selector: &[u8; 4], scope: &[u8; 4]) -> Self {
        Self {
            selector: u32::from_be_bytes(*selector),
            scope: u32::from_be_bytes(*scope),
            element: 0,
        }
    }

    fn read(&self, object: u32, buffer: &mut [u32]) -> Option<usize> {
        let mut used = 0;
        // SAFETY: CoreMediaIO receives room for exactly the provided writable slice.
        let result = unsafe {
            CMIOObjectGetPropertyData(
                object,
                self,
                0,
                ptr::null(),
                size_of_val(buffer) as u32,
                &mut used,
                buffer.as_mut_ptr().cast(),
            )
        };
        (result == 0 && used % 4 == 0 && used as usize / 4 <= buffer.len())
            .then_some(used as usize / 4)
    }

    fn size(&self, object: u32) -> Option<u32> {
        let mut bytes = 0;
        // SAFETY: This property has no qualifier and bytes is a writable UInt32.
        let result =
            unsafe { CMIOObjectGetPropertyDataSize(object, self, 0, ptr::null(), &mut bytes) };
        (result == 0).then_some(bytes)
    }
}

type ListenerBlock = Block<dyn Fn(u32, *const c_void)>;
type ListenerKey = (u32, u32, u32);

pub(super) struct Watch {
    queue: *mut c_void,
    changed: RcBlock<dyn Fn(u32, *const c_void)>,
    topology: RcBlock<dyn Fn(u32, *const c_void)>,
    listeners: BTreeSet<ListenerKey>,
}

const SYSTEM_OBJECT: u32 = 1;
const DEVICES: Property = Property::new(b"dev#", b"glob");
const INPUT_STREAMS: Property = Property::new(b"stm#", b"inpt");
const RUNNING: Property = Property::new(b"gone", b"glob");

fn read_devices() -> anyhow::Result<Vec<u32>> {
    let bytes = DEVICES
        .size(SYSTEM_OBJECT)
        .ok_or_else(|| anyhow::anyhow!("Could not enumerate camera devices"))?;
    if bytes == 0 {
        return Ok(Vec::new());
    }
    if bytes % 4 != 0 || bytes > 1024 {
        anyhow::bail!("Invalid Core Media IO device list size: {bytes}");
    }
    let mut devices = vec![0; bytes as usize / 4];
    let count = DEVICES
        .read(SYSTEM_OBJECT, &mut devices)
        .ok_or_else(|| anyhow::anyhow!("Could not read camera device list"))?;
    devices.truncate(count);
    Ok(devices)
}

impl Watch {
    pub(super) fn new(tx: mpsc::Sender<Message>) -> anyhow::Result<Self> {
        let topology_tx = tx.clone();
        let mut watch = Self {
            // SAFETY: dispatch_get_global_queue(0, 0) returns the default global concurrent queue.
            // Core Media IO retains each block and dispatches it away from the IO thread.
            queue: unsafe { dispatch_get_global_queue(0, 0) },
            changed: RcBlock::new(move |_, _| {
                let _ = tx.send(Message::CameraChanged);
            }),
            topology: RcBlock::new(move |_, _| {
                let _ = topology_tx.send(Message::CameraChanged);
            }),
            listeners: BTreeSet::new(),
        };
        watch.refresh()?;
        Ok(watch)
    }

    pub(super) fn refresh(&mut self) -> anyhow::Result<()> {
        let mut desired = BTreeSet::from([(SYSTEM_OBJECT, DEVICES.selector, DEVICES.scope)]);
        for device in read_devices()? {
            if INPUT_STREAMS.size(device).is_some_and(|bytes| bytes > 0) {
                desired.insert((device, RUNNING.selector, RUNNING.scope));
                desired.insert((device, INPUT_STREAMS.selector, INPUT_STREAMS.scope));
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
        for key in desired
            .difference(&self.listeners)
            .copied()
            .collect::<Vec<_>>()
        {
            self.add(key)?;
            self.listeners.insert(key);
        }
        Ok(())
    }

    fn block(&self, key: ListenerKey) -> *const ListenerBlock {
        if key.0 == 1 || key.1 == u32::from_be_bytes(*b"stm#") {
            &*self.topology
        } else {
            &*self.changed
        }
    }

    fn add(&self, (object, selector, scope): ListenerKey) -> anyhow::Result<()> {
        let address = Property {
            selector,
            scope,
            element: 0,
        };
        // SAFETY: `address` is valid for the call, `self.queue` is a global dispatch queue,
        // and the listener block is retained by `self` and by Core Media IO.
        let status = unsafe {
            CMIOObjectAddPropertyListenerBlock(
                object,
                &address,
                self.queue,
                self.block((object, selector, scope)),
            )
        };
        if status == 0 {
            Ok(())
        } else {
            anyhow::bail!("Could not observe Core Media IO property {selector:#x}: {status}")
        }
    }

    fn remove(&self, (object, selector, scope): ListenerKey) -> anyhow::Result<()> {
        let address = Property {
            selector,
            scope,
            element: 0,
        };
        // SAFETY: `address` is valid for the call, `self.queue` is a global dispatch queue,
        // and the listener block is retained by `self` and by Core Media IO.
        let status = unsafe {
            CMIOObjectRemovePropertyListenerBlock(
                object,
                &address,
                self.queue,
                self.block((object, selector, scope)),
            )
        };
        if status == 0 || status == -50 || status == -2000 {
            Ok(())
        } else {
            anyhow::bail!("Could not remove Core Media IO listener {selector:#x}: {status}")
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        for key in std::mem::take(&mut self.listeners) {
            let _ = self.remove(key);
        }
    }
}

#[link(name = "CoreMediaIO", kind = "framework")]
unsafe extern "C" {
    fn CMIOObjectAddPropertyListenerBlock(
        object: u32,
        address: *const Property,
        queue: *mut c_void,
        listener: *const ListenerBlock,
    ) -> i32;
    fn CMIOObjectRemovePropertyListenerBlock(
        object: u32,
        address: *const Property,
        queue: *mut c_void,
        listener: *const ListenerBlock,
    ) -> i32;
    fn CMIOObjectGetPropertyDataSize(
        object: u32,
        address: *const Property,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn CMIOObjectGetPropertyData(
        object: u32,
        address: *const Property,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: u32,
        used: *mut u32,
        output: *mut c_void,
    ) -> i32;
}

#[link(name = "System", kind = "dylib")]
unsafe extern "C" {
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
}

pub(super) fn in_use() -> Option<bool> {
    let devices = read_devices().ok()?;
    let mut incomplete = false;
    for device in devices {
        match INPUT_STREAMS.size(device) {
            Some(0) => {}
            Some(_) => {
                let mut value = [0];
                if RUNNING.read(device, &mut value) != Some(1) {
                    incomplete = true;
                } else if value[0] != 0 {
                    return Some(true);
                }
            }
            None => incomplete = true,
        }
    }
    (!incomplete).then_some(false)
}
