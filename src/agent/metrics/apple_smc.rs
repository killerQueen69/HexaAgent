//! Read-only Apple Silicon CPU and GPU temperatures. SMC keys vary by chip.
use std::ffi::{c_char, c_void};

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *const c_void;
    fn IOServiceGetMatchingService(port: u32, matching: *const c_void) -> u32;
    fn IOServiceOpen(service: u32, task: u32, kind: u32, connection: *mut u32) -> i32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IOServiceClose(connection: u32) -> i32;
    fn IOConnectCallStructMethod(
        connection: u32,
        selector: u32,
        input: *const Request,
        input_size: usize,
        output: *mut Request,
        output_size: *mut usize,
    ) -> i32;
}

unsafe extern "C" {
    static mach_task_self_: u32;
}

const READ_BYTES: u8 = 5;
const READ_KEY_AT_INDEX: u8 = 8;
const READ_KEY_INFO: u8 = 9;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KeyInfo {
    size: u32,
    kind: u32,
    attributes: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Default)]
struct Request {
    key: u32,
    version_and_limits: [u8; 24],
    info: KeyInfo,
    result: u8,
    status: u8,
    command: u8,
    reserved: u8,
    index: u32,
    bytes: [u8; 32],
}

const _: () = assert!(std::mem::size_of::<Request>() == 80);

struct Connection(u32);

impl Connection {
    fn open() -> Option<Self> {
        let mut connection = 0;
        // SAFETY: Matching consumes the dictionary, and the opened connection is owned by Self.
        unsafe {
            let matching = IOServiceMatching(c"AppleSMCKeysEndpoint".as_ptr());
            if matching.is_null() {
                return None;
            }
            let service = IOServiceGetMatchingService(0, matching);
            if service == 0 {
                return None;
            }
            let result = IOServiceOpen(service, mach_task_self_, 0, &mut connection);
            IOObjectRelease(service);
            if result == 0 && connection != 0 {
                Some(Self(connection))
            } else {
                None
            }
        }
    }

    fn read(&self, input: Request) -> Option<Request> {
        let mut output = Request::default();
        let size = std::mem::size_of::<Request>();
        let mut output_size = size;
        // SAFETY: Both buffers have the SMC ABI layout and their actual sizes are passed.
        let result = unsafe {
            IOConnectCallStructMethod(self.0, 2, &input, size, &mut output, &mut output_size)
        };
        (result == 0 && output_size == size && output.result == 0).then_some(output)
    }

    fn key_info(&self, key: u32) -> Option<KeyInfo> {
        Some(
            self.read(Request {
                key,
                command: READ_KEY_INFO,
                ..Request::default()
            })?
            .info,
        )
    }

    fn read_bytes(&self, key: u32, info: KeyInfo) -> Option<[u8; 32]> {
        Some(
            self.read(Request {
                key,
                info,
                command: READ_BYTES,
                ..Request::default()
            })?
            .bytes,
        )
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: The connection is owned and closed exactly once.
        unsafe { IOServiceClose(self.0) };
    }
}

pub(super) struct Temperatures {
    connection: Connection,
    cpu: Vec<(u32, KeyInfo)>,
    gpu: Vec<(u32, KeyInfo)>,
}

impl Temperatures {
    pub(super) fn open() -> Option<Self> {
        let connection = Connection::open()?;
        let key = u32::from_be_bytes(*b"#KEY");
        let info = connection.key_info(key)?;
        if info.size != 4 {
            return None;
        }
        let count = u32::from_be_bytes(connection.read_bytes(key, info)?[..4].try_into().ok()?);
        let mut cpu = Vec::new();
        let mut gpu = Vec::new();
        for index in 0..count {
            let Some(entry) = connection.read(Request {
                index,
                command: READ_KEY_AT_INDEX,
                ..Request::default()
            }) else {
                continue;
            };
            // Tp and Te are CPU performance and efficiency clusters, and Tg is GPU.
            let target = match entry.key.to_be_bytes() {
                [b'T', b'p' | b'e', ..] => &mut cpu,
                [b'T', b'g', ..] => &mut gpu,
                _ => continue,
            };
            if let Some(info) = connection.key_info(entry.key)
                && (info.kind.to_be_bytes(), info.size) == (*b"flt ", 4)
            {
                target.push((entry.key, info));
            }
        }
        Some(Self {
            connection,
            cpu,
            gpu,
        })
    }

    pub(super) fn read(&self) -> (Option<f64>, Option<f64>) {
        let hottest = |sensors: &[(u32, KeyInfo)]| {
            sensors
                .iter()
                .filter_map(|&(key, info)| {
                    let bytes = self.connection.read_bytes(key, info)?;
                    let value = f64::from(f32::from_le_bytes(bytes[..4].try_into().ok()?));
                    (value > 0.0 && value <= 150.0).then_some(value)
                })
                .reduce(f64::max)
        };
        (hottest(&self.cpu), hottest(&self.gpu))
    }
}
