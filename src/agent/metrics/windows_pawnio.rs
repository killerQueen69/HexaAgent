//! Pure-Rust PawnIO client and optional read-only Windows sensor service.
//!
//! Embeds official signed PawnIO modules (`AMDFamily17.bin`, `IntelMSR.bin`,
//! `IntelPCHThermal.bin`, LGPL-2.1-or-later) and talks to `PawnIO` solely over
//! its documented device IO control interface.

use super::{
    decode_amd_zen_temp, decode_intel_package_therm_status, decode_intel_pch_temp,
    decode_intel_therm_status, decode_intel_tj_max, decode_sensor_sample, encode_sensor_sample,
    windows_temps::read_acpi_wmi_temps,
};
use crate::windows_com::ComGuard;
use std::{
    ffi::c_void,
    mem::size_of,
    ptr,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicPtr, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ,
            GENERIC_WRITE, HANDLE, HLOCAL, LocalFree, WAIT_ABANDONED, WAIT_OBJECT_0,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE,
            FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SYNCHRONIZE, WriteFile,
        },
        System::{
            Com::COINIT_MULTITHREADED,
            IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED},
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
                PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
            },
            Services::{
                RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
                SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
                SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE,
                SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW,
                SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
            },
            Threading::{
                CreateEventW, CreateMutexW, INFINITE, OpenMutexW, ReleaseMutex, ResetEvent,
                SYNCHRONIZATION_ACCESS_RIGHTS, SetEvent, WaitForMultipleObjects,
                WaitForSingleObject,
            },
        },
    },
    core::{PCWSTR, PWSTR, s, w},
};

pub(crate) const SENSOR_SERVICE_ARG: &str = "--sensor-service";
pub(crate) const SENSOR_PIPE_NAME: PCWSTR = w!(r"\\.\pipe\HexaAgentSensors");
const SENSOR_SERVICE_NAME: PCWSTR = w!("HexaAgentSensors");

const PAWNIO_DEVICE_TYPE: u32 = 41394;
const IOCTL_PIO_LOAD_BINARY: u32 = (PAWNIO_DEVICE_TYPE << 16) | (0x821 << 2);
const IOCTL_PIO_EXECUTE_FN: u32 = (PAWNIO_DEVICE_TYPE << 16) | (0x841 << 2);
const FN_NAME_LEN: usize = 32;

const AMD_ZEN_THM_TCON_CUR_TMP: u64 = 0x0005_9800;
const MSR_IA32_TEMPERATURE_TARGET: u64 = 0x0000_01A2;
const MSR_IA32_THERM_STATUS: u64 = 0x0000_019C;
const MSR_IA32_PACKAGE_THERM_STATUS: u64 = 0x0000_01B1;

const AMD_FAMILY17_BIN: &[u8] = include_bytes!("../../../assets/pawnio/AMDFamily17.bin");
const INTEL_MSR_BIN: &[u8] = include_bytes!("../../../assets/pawnio/IntelMSR.bin");
const INTEL_PCH_BIN: &[u8] = include_bytes!("../../../assets/pawnio/IntelPCHThermal.bin");

const RETRY_INTERVAL: Duration = Duration::from_secs(60);

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned Win32 handle not closed elsewhere.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct PawnModule {
    handle: OwnedHandle,
}

impl PawnModule {
    fn open_and_load(blob: &[u8]) -> Option<Self> {
        let handle = open_pawnio_handle()?;
        let mut written = 0u32;
        // SAFETY: `handle` is an open PawnIO device handle and `blob` is a valid byte slice.
        let ok = unsafe {
            DeviceIoControl(
                handle.0,
                IOCTL_PIO_LOAD_BINARY,
                Some(blob.as_ptr().cast()),
                u32::try_from(blob.len()).ok()?,
                None,
                0,
                Some(&mut written),
                None,
            )
            .is_ok()
        };
        ok.then_some(Self { handle })
    }

    fn execute<const IN: usize, const OUT: usize>(
        &self,
        name: &str,
        inputs: [u64; IN],
    ) -> Option<[u64; OUT]> {
        if name.len() >= FN_NAME_LEN || IN > 4 || OUT > 4 {
            return None;
        }
        let mut in_buf = [0u8; FN_NAME_LEN + 4 * size_of::<u64>()];
        in_buf[..name.len()].copy_from_slice(name.as_bytes());
        for (idx, value) in inputs.iter().enumerate() {
            let offset = FN_NAME_LEN + idx * size_of::<u64>();
            in_buf[offset..offset + size_of::<u64>()].copy_from_slice(&value.to_le_bytes());
        }
        let in_len = (FN_NAME_LEN + IN * size_of::<u64>()) as u32;
        let mut out_buf = [0u64; OUT];
        let out_len = (OUT * size_of::<u64>()) as u32;
        let mut written = 0u32;
        // SAFETY: `self.handle.0` is a loaded PawnIO handle; input and output buffers match `in_len` and `out_len`.
        let ok = unsafe {
            DeviceIoControl(
                self.handle.0,
                IOCTL_PIO_EXECUTE_FN,
                Some(in_buf.as_ptr().cast()),
                in_len,
                (OUT > 0).then(|| out_buf.as_mut_ptr().cast()),
                out_len,
                Some(&mut written),
                None,
            )
            .is_ok()
        };
        (ok && written >= out_len).then_some(out_buf)
    }
}

fn open_pawnio_handle() -> Option<OwnedHandle> {
    for device in [w!(r"\\?\GLOBALROOT\Device\PawnIO"), w!(r"\\.\PawnIO")] {
        // SAFETY: Standard Win32 `CreateFileW` open on the PawnIO device object or DOS symlink.
        if let Ok(handle) = unsafe {
            CreateFileW(
                device,
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        } {
            return Some(OwnedHandle(handle));
        }
    }
    open_pawnio_nt_device()
}

fn open_pawnio_nt_device() -> Option<OwnedHandle> {
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }
    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root_directory: HANDLE,
        object_name: *const UnicodeString,
        attributes: u32,
        security_descriptor: *mut c_void,
        security_quality_of_service: *mut c_void,
    }
    #[repr(C)]
    struct IoStatusBlock {
        status: i32,
        information: usize,
    }
    type NtOpenFileFn = unsafe extern "system" fn(
        *mut HANDLE,
        u32,
        *const ObjectAttributes,
        *mut IoStatusBlock,
        u32,
        u32,
    ) -> i32;

    // SAFETY: `ntdll.dll` is always loaded; `NtOpenFile` follows the standard NT syscall ABI.
    let nt_open_file = unsafe {
        let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
        let proc = GetProcAddress(ntdll, s!("NtOpenFile"))?;
        std::mem::transmute::<unsafe extern "system" fn() -> isize, NtOpenFileFn>(proc)
    };
    let path: Vec<u16> = r"\Device\PawnIO".encode_utf16().chain([0]).collect();
    let byte_len = ((path.len() - 1) * size_of::<u16>()) as u16;
    let ustr = UnicodeString {
        length: byte_len,
        maximum_length: byte_len + 2,
        buffer: path.as_ptr(),
    };
    const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
    const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
    const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;

    let attr = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root_directory: HANDLE::default(),
        object_name: &ustr,
        attributes: OBJ_CASE_INSENSITIVE,
        security_descriptor: ptr::null_mut(),
        security_quality_of_service: ptr::null_mut(),
    };
    let mut handle = HANDLE::default();
    let mut iosb = IoStatusBlock {
        status: 0,
        information: 0,
    };
    // SAFETY: All pointers reference valid stack structures for the duration of `NtOpenFile`.
    let status = unsafe {
        nt_open_file(
            &mut handle,
            GENERIC_READ.0 | GENERIC_WRITE.0 | SYNCHRONIZE.0,
            &attr,
            &mut iosb,
            (FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0,
            FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE,
        )
    };
    (status >= 0 && !handle.is_invalid()).then_some(OwnedHandle(handle))
}

#[derive(Clone, Debug)]
enum CpuTopology {
    AmdZen { brand: String },
    Intel { has_pkg_therm: bool },
    Unsupported,
}

#[cfg(target_arch = "x86_64")]
fn detect_cpu_topology() -> CpuTopology {
    use std::arch::x86_64::__cpuid;

    let leaf0 = __cpuid(0);
    let mut vendor = [0u8; 12];
    vendor[0..4].copy_from_slice(&leaf0.ebx.to_le_bytes());
    vendor[4..8].copy_from_slice(&leaf0.edx.to_le_bytes());
    vendor[8..12].copy_from_slice(&leaf0.ecx.to_le_bytes());

    if &vendor == b"GenuineIntel" {
        let has_pkg_therm = leaf0.eax >= 6 && (__cpuid(6).eax & (1 << 6)) != 0;
        return CpuTopology::Intel { has_pkg_therm };
    }
    if &vendor == b"AuthenticAMD" {
        let leaf1 = __cpuid(1);
        let base_family = (leaf1.eax >> 8) & 0xF;
        let ext_family = (leaf1.eax >> 20) & 0xFF;
        let family = if base_family == 0xF {
            base_family + ext_family
        } else {
            base_family
        };
        if (0x17..=0x1A).contains(&family) {
            return CpuTopology::AmdZen {
                brand: read_cpu_brand(),
            };
        }
    }
    CpuTopology::Unsupported
}

#[cfg(not(target_arch = "x86_64"))]
fn detect_cpu_topology() -> CpuTopology {
    CpuTopology::Unsupported
}

#[cfg(target_arch = "x86_64")]
fn read_cpu_brand() -> String {
    use std::arch::x86_64::__cpuid;

    let max_ext = __cpuid(0x8000_0000).eax;
    if max_ext < 0x8000_0004 {
        return String::new();
    }
    let mut bytes = [0u8; 48];
    for (idx, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004]
        .into_iter()
        .enumerate()
    {
        let res = __cpuid(leaf);
        let base = idx * 16;
        bytes[base..base + 4].copy_from_slice(&res.eax.to_le_bytes());
        bytes[base + 4..base + 8].copy_from_slice(&res.ebx.to_le_bytes());
        bytes[base + 8..base + 12].copy_from_slice(&res.ecx.to_le_bytes());
        bytes[base + 12..base + 16].copy_from_slice(&res.edx.to_le_bytes());
    }
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_owned()
}

struct PciBusGuard {
    mutex: Option<OwnedHandle>,
    locked: bool,
}

impl PciBusGuard {
    fn acquire() -> Self {
        let name = w!(r"Global\Access_PCI");
        // SAFETY: Opening or creating a named Win32 mutex with a valid wide string literal.
        let mutex = unsafe {
            OpenMutexW(SYNCHRONIZATION_ACCESS_RIGHTS(SYNCHRONIZE.0), false, name)
                .or_else(|_| CreateMutexW(None, false, name))
                .ok()
                .map(OwnedHandle)
        };
        let locked = mutex.as_ref().is_some_and(|handle| {
            // SAFETY: `handle.0` is an open mutex handle; wait up to 10 ms.
            let wait = unsafe { WaitForSingleObject(handle.0, 10) };
            wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED
        });
        Self { mutex, locked }
    }
}

impl Drop for PciBusGuard {
    fn drop(&mut self) {
        if self.locked
            && let Some(handle) = &self.mutex
        {
            // SAFETY: This guard acquired `handle.0` and releases it exactly once.
            let _ = unsafe { ReleaseMutex(handle.0) };
        }
    }
}

enum LoadedCpu {
    AmdZen {
        module: PawnModule,
        brand: String,
    },
    Intel {
        msr: PawnModule,
        tj_max: f64,
        has_pkg_therm: bool,
        pch: Option<PawnModule>,
    },
}

pub(super) struct PawnIoReader {
    topology: CpuTopology,
    loaded: Option<LoadedCpu>,
    next_retry: Option<Instant>,
}

impl PawnIoReader {
    pub(super) fn new() -> Self {
        Self {
            topology: detect_cpu_topology(),
            loaded: None,
            next_retry: None,
        }
    }

    pub(super) fn read(&mut self) -> (Option<f64>, Option<f64>) {
        if matches!(self.topology, CpuTopology::Unsupported) {
            return (None, None);
        }
        if self.loaded.is_none() {
            let now = Instant::now();
            if self.next_retry.is_some_and(|retry| now < retry) {
                return (None, None);
            }
            self.loaded = self.try_load();
            if self.loaded.is_none() {
                self.next_retry = Some(now + RETRY_INTERVAL);
                return (None, None);
            }
        }

        let Some(loaded) = &self.loaded else {
            return (None, None);
        };
        match loaded {
            LoadedCpu::AmdZen { module, brand } => {
                let _pci = PciBusGuard::acquire();
                let raw = module
                    .execute::<1, 1>("ioctl_read_smn", [AMD_ZEN_THM_TCON_CUR_TMP])
                    .map(|out| out[0] as u32);
                let cpu = raw.and_then(|value| decode_amd_zen_temp(value, brand));
                if raw.is_none() {
                    self.loaded = None;
                    self.next_retry = Some(Instant::now() + RETRY_INTERVAL);
                }
                (cpu, None)
            }
            LoadedCpu::Intel {
                msr,
                tj_max,
                has_pkg_therm,
                pch,
            } => {
                let pkg = (*has_pkg_therm)
                    .then(|| {
                        msr.execute::<1, 1>("ioctl_read_msr", [MSR_IA32_PACKAGE_THERM_STATUS])
                            .and_then(|out| decode_intel_package_therm_status(out[0], *tj_max))
                    })
                    .flatten();
                let cpu = pkg.or_else(|| {
                    msr.execute::<1, 1>("ioctl_read_msr", [MSR_IA32_THERM_STATUS])
                        .and_then(|out| decode_intel_therm_status(out[0], *tj_max))
                });
                let chipset = pch.as_ref().and_then(|pch_mod| {
                    let [raw, route] = pch_mod.execute::<0, 2>("ioctl_read_raw", [])?;
                    decode_intel_pch_temp(raw, route)
                });
                if cpu.is_none() && chipset.is_none() {
                    self.loaded = None;
                    self.next_retry = Some(Instant::now() + RETRY_INTERVAL);
                }
                (cpu, chipset)
            }
        }
    }

    fn try_load(&self) -> Option<LoadedCpu> {
        match &self.topology {
            CpuTopology::AmdZen { brand } => {
                let module = PawnModule::open_and_load(AMD_FAMILY17_BIN)?;
                Some(LoadedCpu::AmdZen {
                    module,
                    brand: brand.clone(),
                })
            }
            CpuTopology::Intel { has_pkg_therm } => {
                let msr = PawnModule::open_and_load(INTEL_MSR_BIN)?;
                let target_raw = msr
                    .execute::<1, 1>("ioctl_read_msr", [MSR_IA32_TEMPERATURE_TARGET])
                    .map_or(0, |out| out[0]);
                let tj_max = decode_intel_tj_max(target_raw);
                let pch = PawnModule::open_and_load(INTEL_PCH_BIN);
                Some(LoadedCpu::Intel {
                    msr,
                    tj_max,
                    has_pkg_therm: *has_pkg_therm,
                    pch,
                })
            }
            CpuTopology::Unsupported => None,
        }
    }
}

/// Reads `[cpu_c, chipset_c]` from the optional `HexaAgentSensors` LocalSystem pipe.
pub(super) fn read_sensor_pipe() -> (Option<f64>, Option<f64>) {
    let open = || {
        // SAFETY: Standard Win32 `CreateFileW` read-only open on the local named pipe.
        unsafe {
            CreateFileW(
                SENSOR_PIPE_NAME,
                GENERIC_READ.0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
    };
    let handle = match open() {
        Ok(handle) => handle,
        Err(err) if err.code() == ERROR_PIPE_BUSY.to_hresult() => {
            // SAFETY: Waits briefly for the single-instance sensor pipe to become available.
            if unsafe { !WaitNamedPipeW(SENSOR_PIPE_NAME, PIPE_CLIENT_TIMEOUT_MS).as_bool() } {
                return (None, None);
            }
            let Ok(handle) = open() else {
                return (None, None);
            };
            handle
        }
        Err(_) => return (None, None),
    };
    let handle = OwnedHandle(handle);
    let mut buf = [0u8; 16];
    let mut read = 0u32;
    // SAFETY: `handle.0` is an open readable pipe handle and `buf` has 16 bytes of storage.
    let ok = unsafe { ReadFile(handle.0, Some(&mut buf), Some(&mut read), None).is_ok() };
    if ok && read as usize == buf.len() {
        decode_sensor_sample(&buf)
    } else {
        (None, None)
    }
}

static STOP_SERVICE: AtomicBool = AtomicBool::new(false);
static SERVICE_STATUS_HANDLE_SLOT: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static STOP_EVENT_SLOT: Mutex<Option<usize>> = Mutex::new(None);

const PIPE_CLIENT_TIMEOUT_MS: u32 = 250;

/// Entry point for `hexa-agent.exe --sensor-service`.
/// Runs as a Windows Service (LocalSystem) serving read-only CPU/chipset
/// temperatures from PawnIO over `\\.\pipe\HexaAgentSensors`.
pub(crate) fn run_sensor_service() -> std::process::ExitCode {
    let mut name: Vec<u16> = "HexaAgentSensors".encode_utf16().chain([0]).collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: `table` is null-terminated and valid for the lifetime of `StartServiceCtrlDispatcherW`.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.is_ok() {
        return std::process::ExitCode::SUCCESS;
    }
    // If launched directly from an elevated console (not via SCM), serve in-process.
    serve_sensor_pipe();
    std::process::ExitCode::SUCCESS
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    STOP_SERVICE.store(false, Ordering::SeqCst);
    // SAFETY: Registering the SCM control handler with a valid static service name and callback.
    let Ok(status_handle) =
        (unsafe { RegisterServiceCtrlHandlerExW(SENSOR_SERVICE_NAME, Some(service_ctrl), None) })
    else {
        return;
    };
    SERVICE_STATUS_HANDLE_SLOT.store(status_handle.0, Ordering::SeqCst);
    set_service_status(status_handle, SERVICE_START_PENDING.0, 0);
    set_service_status(
        status_handle,
        SERVICE_RUNNING.0,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
    );
    serve_sensor_pipe();
    set_service_status(status_handle, SERVICE_STOPPED.0, 0);
}

unsafe extern "system" fn service_ctrl(
    control: u32,
    _event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    let handle = SERVICE_STATUS_HANDLE(SERVICE_STATUS_HANDLE_SLOT.load(Ordering::SeqCst));
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP_SERVICE.store(true, Ordering::SeqCst);
            set_service_status(handle, SERVICE_STOP_PENDING.0, 0);
            let slot = STOP_EVENT_SLOT
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(ev) = *slot {
                // SAFETY: `STOP_EVENT_SLOT` holds a live manual-reset event while locked;
                // `StopEventGuard` clears it under this mutex before `OwnedHandle` closes it.
                let _ = unsafe { SetEvent(HANDLE(ev as *mut c_void)) };
            }
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
    }
}

fn set_service_status(handle: SERVICE_STATUS_HANDLE, state: u32, controls_accepted: u32) {
    if handle.0.is_null() {
        return;
    }
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE(state),
        dwControlsAccepted: controls_accepted,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    };
    // SAFETY: `handle` is the valid SCM status handle and `status` is initialized.
    let _ = unsafe { SetServiceStatus(handle, &status) };
}

/// Waits for an overlapped pipe operation with a bounded timeout and stop signal.
/// Always cancels and drains the operation before returning so stack `OVERLAPPED` and
/// buffers are never touched by the kernel after return.
unsafe fn wait_overlapped(
    pipe: HANDLE,
    ov: &OVERLAPPED,
    io_event: HANDLE,
    stop_event: HANDLE,
    timeout_ms: u32,
) -> bool {
    let handles = [io_event, stop_event];
    // SAFETY: Caller guarantees `pipe`, `ov`, `io_event`, and `stop_event` are valid live handles.
    let wait = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
    let mut transferred = 0u32;
    if wait == WAIT_OBJECT_0 {
        // SAFETY: `io_event` signaled completion for `ov` on `pipe`.
        return unsafe { GetOverlappedResult(pipe, ov, &mut transferred, false).is_ok() };
    }
    // SAFETY: Cancel and wait for kernel completion before caller reclaims `ov` and its buffer.
    unsafe {
        let _ = CancelIoEx(pipe, Some(ptr::from_ref(ov)));
        let _ = GetOverlappedResult(pipe, ov, &mut transferred, true);
    }
    false
}

fn serve_sensor_pipe() {
    let _com = ComGuard::init_best_effort(COINIT_MULTITHREADED);
    let mut reader = PawnIoReader::new();
    let mut acpi_wmi_next_retry: Option<Instant> = None;
    // SAFETY: Creating manual-reset unnamed Win32 events for overlapped I/O and shutdown signaling.
    let Ok(stop_event) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
        return;
    };
    let stop_event = OwnedHandle(stop_event);
    // SAFETY: Creating manual-reset unnamed Win32 event for overlapped pipe I/O.
    let Ok(io_event) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
        return;
    };
    let io_event = OwnedHandle(io_event);

    struct StopEventGuard;
    impl Drop for StopEventGuard {
        fn drop(&mut self) {
            let mut slot = STOP_EVENT_SLOT
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = None;
        }
    }
    {
        let mut slot = STOP_EVENT_SLOT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Some(stop_event.0.0 as usize);
    }
    let _stop_guard = StopEventGuard;
    if STOP_SERVICE.load(Ordering::SeqCst) {
        // SAFETY: `stop_event.0` is a valid event handle owned by this function.
        let _ = unsafe { SetEvent(stop_event.0) };
        return;
    }

    // SYSTEM & Administrators: full access; Authenticated Users: read-only.
    let sddl = w!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;AU)");
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: Converts a static SDDL string into a heap-allocated Win32 security descriptor.
    let has_sd = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, SDDL_REVISION_1, &mut sd, None)
            .is_ok()
    };
    struct SdGuard(PSECURITY_DESCRIPTOR);
    impl Drop for SdGuard {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: `self.0` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
                let _ = unsafe { LocalFree(HLOCAL(self.0.0)) };
            }
        }
    }
    let _sd_guard = SdGuard(sd);

    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let sa_ptr = has_sd.then_some(&sa as *const SECURITY_ATTRIBUTES);

    // Duplex server handle lets us detect client close via overlapped read EOF while
    // the DACL keeps Authenticated Users strictly read-only (`GR`).
    // SAFETY: Creates the exclusive overlapped local named pipe instance with the read-only client DACL.
    let pipe = unsafe {
        CreateNamedPipeW(
            SENSOR_PIPE_NAME,
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            64,
            16,
            1000,
            sa_ptr,
        )
    };
    if pipe.is_invalid() {
        return;
    }
    let pipe = OwnedHandle(pipe);

    while !STOP_SERVICE.load(Ordering::SeqCst) {
        // SAFETY: `io_event.0` is a valid manual-reset event.
        let _ = unsafe { ResetEvent(io_event.0) };
        let mut ov = OVERLAPPED {
            hEvent: io_event.0,
            ..Default::default()
        };
        // SAFETY: `pipe.0` is a valid overlapped named pipe server handle and `ov` lives through `wait_overlapped`.
        let connected = unsafe {
            match ConnectNamedPipe(pipe.0, Some(ptr::from_mut(&mut ov))) {
                Ok(()) => true,
                Err(err) if err.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
                Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                    wait_overlapped(pipe.0, &ov, io_event.0, stop_event.0, INFINITE)
                }
                Err(_) => false,
            }
        };
        if !connected {
            if STOP_SERVICE.load(Ordering::SeqCst) {
                break;
            }
            // SAFETY: Wait up to 250 ms or wake immediately on service stop.
            let _ = unsafe { WaitForSingleObject(stop_event.0, PIPE_CLIENT_TIMEOUT_MS) };
            continue;
        }
        if STOP_SERVICE.load(Ordering::SeqCst) {
            // SAFETY: `pipe.0` is connected and being torn down on service stop.
            let _ = unsafe { DisconnectNamedPipe(pipe.0) };
            break;
        }
        let (mut cpu, mut chipset) = reader.read();
        if (cpu.is_none() || chipset.is_none())
            && acpi_wmi_next_retry.is_none_or(|at| Instant::now() >= at)
        {
            let (acpi_cpu, acpi_chipset) = read_acpi_wmi_temps();
            if acpi_cpu.is_none() && acpi_chipset.is_none() {
                acpi_wmi_next_retry = Some(Instant::now() + RETRY_INTERVAL);
            } else {
                acpi_wmi_next_retry = None;
                cpu = cpu.or(acpi_cpu);
                chipset = chipset.or(acpi_chipset);
            }
        }
        let payload = encode_sensor_sample(cpu, chipset);

        // SAFETY: `io_event.0` is a valid manual-reset event.
        let _ = unsafe { ResetEvent(io_event.0) };
        let mut write_ov = OVERLAPPED {
            hEvent: io_event.0,
            ..Default::default()
        };
        // SAFETY: `pipe.0` is connected and `payload`/`write_ov` remain live through `wait_overlapped`.
        let wrote = unsafe {
            match WriteFile(
                pipe.0,
                Some(&payload),
                None,
                Some(ptr::from_mut(&mut write_ov)),
            ) {
                Ok(()) => true,
                Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => wait_overlapped(
                    pipe.0,
                    &write_ov,
                    io_event.0,
                    stop_event.0,
                    PIPE_CLIENT_TIMEOUT_MS,
                ),
                Err(_) => false,
            }
        };
        if wrote && !STOP_SERVICE.load(Ordering::SeqCst) {
            // Wait up to 250 ms for the read-only client to finish reading and close its handle
            // (completing with `ERROR_BROKEN_PIPE`) instead of blocking forever in `FlushFileBuffers`.
            // SAFETY: `io_event.0` is a valid manual-reset event.
            let _ = unsafe { ResetEvent(io_event.0) };
            let mut drain = [0u8; 1];
            let mut drain_ov = OVERLAPPED {
                hEvent: io_event.0,
                ..Default::default()
            };
            // SAFETY: `drain` and `drain_ov` stay live until `wait_overlapped` cancels and drains I/O.
            unsafe {
                if let Err(err) = ReadFile(
                    pipe.0,
                    Some(&mut drain),
                    None,
                    Some(ptr::from_mut(&mut drain_ov)),
                ) && err.code() == ERROR_IO_PENDING.to_hresult()
                {
                    let _ = wait_overlapped(
                        pipe.0,
                        &drain_ov,
                        io_event.0,
                        stop_event.0,
                        PIPE_CLIENT_TIMEOUT_MS,
                    );
                }
            }
        }
        // SAFETY: `pipe.0` is connected and ready to disconnect for the next client.
        let _ = unsafe { DisconnectNamedPipe(pipe.0) };
    }
}
