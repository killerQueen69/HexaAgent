//! Native Windows CPU, GPU, and chipset temperature readers.
use super::{
    HwmSensorKind, PdhCounter, classify_hwm_sensor, kelvin_to_celsius,
    windows_pawnio::{PawnIoReader, read_sensor_pipe},
};
use crate::windows_com::ComGuard;
use std::{
    collections::BTreeSet,
    ffi::c_void,
    mem::size_of,
    ptr,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{FreeLibrary, HMODULE},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoSetProxyBlanket,
                EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
            },
            LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
            Wmi::{
                IWbemLocator, IWbemServices, WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY,
                WBEM_GENERIC_FLAG_TYPE, WbemLocator,
            },
        },
    },
    core::{BSTR, HRESULT, VARIANT, s, w},
};

const WMI_RETRY_INTERVAL: Duration = Duration::from_secs(60);
const WMI_NEXT_TIMEOUT_MS: i32 = 1500;

pub(super) struct WindowsTemperatures {
    pawnio: PawnIoReader,
    amd_adl: LazyVendor<AmdAdl>,
    nvidia_nvml: LazyVendor<NvidiaNvml>,
    thermal_zones_hp: Option<PdhCounter>,
    thermal_zones: Option<PdhCounter>,
    hwm_next_retry: Option<Instant>,
    acpi_wmi_next_retry: Option<Instant>,
    _com: ComGuard,
}

impl WindowsTemperatures {
    pub(super) fn new() -> Self {
        Self {
            pawnio: PawnIoReader::new(),
            amd_adl: LazyVendor::Unloaded,
            nvidia_nvml: LazyVendor::Unloaded,
            thermal_zones_hp: PdhCounter::open(
                r"\Thermal Zone Information(*)\High Precision Temperature",
            ),
            thermal_zones: PdhCounter::open(r"\Thermal Zone Information(*)\Temperature"),
            hwm_next_retry: None,
            acpi_wmi_next_retry: None,
            _com: ComGuard::init_best_effort(COINIT_MULTITHREADED),
        }
    }

    pub(super) fn read(&mut self) -> (Option<f64>, Option<f64>, Option<f64>) {
        let (mut cpu, mut chipset) = self.pawnio.read();
        if cpu.is_none() || chipset.is_none() {
            let (pipe_cpu, pipe_chipset) = read_sensor_pipe();
            cpu = cpu.or(pipe_cpu);
            chipset = chipset.or(pipe_chipset);
        }

        let mut gpu = read_d3dkmt_gpu_temp()
            .or_else(|| {
                self.amd_adl
                    .get_or_init(AmdAdl::open)
                    .and_then(AmdAdl::read)
            })
            .or_else(|| {
                self.nvidia_nvml
                    .get_or_init(NvidiaNvml::open)
                    .and_then(NvidiaNvml::read)
            });

        if (cpu.is_none() || gpu.is_none() || chipset.is_none())
            && self.hwm_next_retry.is_none_or(|at| Instant::now() >= at)
        {
            let (wmi_cpu, wmi_gpu, wmi_chipset) = read_hwm_wmi();
            if wmi_cpu.is_none() && wmi_gpu.is_none() && wmi_chipset.is_none() {
                self.hwm_next_retry = Some(Instant::now() + WMI_RETRY_INTERVAL);
            } else {
                self.hwm_next_retry = None;
                cpu = cpu.or(wmi_cpu);
                gpu = gpu.or(wmi_gpu);
                chipset = chipset.or(wmi_chipset);
            }
        }

        if cpu.is_none() || chipset.is_none() {
            let (tz_cpu, tz_chipset) = self.read_thermal_zones();
            cpu = cpu.or(tz_cpu);
            chipset = chipset.or(tz_chipset);
        }

        if (cpu.is_none() || chipset.is_none())
            && self
                .acpi_wmi_next_retry
                .is_none_or(|at| Instant::now() >= at)
        {
            let (wmi_cpu, wmi_chipset) = read_acpi_wmi_temps();
            if wmi_cpu.is_none() && wmi_chipset.is_none() {
                self.acpi_wmi_next_retry = Some(Instant::now() + WMI_RETRY_INTERVAL);
            } else {
                self.acpi_wmi_next_retry = None;
                cpu = cpu.or(wmi_cpu);
                chipset = chipset.or(wmi_chipset);
            }
        }

        (cpu, gpu, chipset)
    }

    fn read_thermal_zones(&self) -> (Option<f64>, Option<f64>) {
        let mut cpu_preferred: Option<f64> = None;
        let mut cpu_fallback: Option<f64> = None;
        let mut chipset: Option<f64> = None;
        for counter in [&self.thermal_zones_hp, &self.thermal_zones]
            .into_iter()
            .flatten()
        {
            for (name, raw) in counter.read_items() {
                accumulate_thermal_zone(
                    &name,
                    raw,
                    &mut cpu_preferred,
                    &mut cpu_fallback,
                    &mut chipset,
                );
            }
            if cpu_preferred.or(cpu_fallback).is_some() || chipset.is_some() {
                break;
            }
        }
        (cpu_preferred.or(cpu_fallback), chipset)
    }
}

fn accumulate_thermal_zone(
    name: &str,
    raw: f64,
    cpu_preferred: &mut Option<f64>,
    cpu_fallback: &mut Option<f64>,
    chipset: &mut Option<f64>,
) {
    let Some(celsius) = kelvin_to_celsius(raw) else {
        return;
    };
    let name = name.to_ascii_lowercase();
    if name.contains("pch") || name.contains("chipset") {
        *chipset = Some(chipset.map_or(celsius, |cur| cur.max(celsius)));
    } else if ["cpu", "pkg", "core", "soc", "tctl", "tdie", "tz00", "thm"]
        .iter()
        .any(|needle| name.contains(needle))
    {
        *cpu_preferred = Some(cpu_preferred.map_or(celsius, |cur| cur.max(celsius)));
    } else {
        *cpu_fallback = Some(cpu_fallback.map_or(celsius, |cur| cur.max(celsius)));
    }
}

fn connect_wmi(namespace: &str) -> Option<IWbemServices> {
    // SAFETY: Caller has initialized COM on this thread via `ComGuard`.
    let locator: IWbemLocator =
        unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }.ok()?;
    // SAFETY: `locator` is a valid COM object and all BSTR arguments are valid.
    let services = unsafe {
        locator.ConnectServer(
            &BSTR::from(namespace),
            &BSTR::new(),
            &BSTR::new(),
            &BSTR::new(),
            0,
            &BSTR::new(),
            None,
        )
    }
    .ok()?;
    const RPC_C_AUTHN_WINNT: u32 = 10;
    // SAFETY: `services` is a valid WMI proxy interface.
    let _ = unsafe {
        CoSetProxyBlanket(
            &services,
            RPC_C_AUTHN_WINNT,
            0,
            None,
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )
    };
    Some(services)
}

fn variant_to_f64(var: &VARIANT) -> Option<f64> {
    f64::try_from(var)
        .ok()
        .or_else(|| u32::try_from(var).ok().map(f64::from))
        .or_else(|| i32::try_from(var).ok().map(f64::from))
        .or_else(|| u64::try_from(var).ok().map(|v| v as f64))
        .or_else(|| i64::try_from(var).ok().map(|v| v as f64))
        .or_else(|| {
            BSTR::try_from(var)
                .ok()
                .and_then(|s| s.to_string().trim().parse::<f64>().ok())
        })
}

/// Queries ACPI thermal zones via `root\wmi` (`MSAcpi_ThermalZoneTemperature`, requires elevation
/// or LocalSystem) and `root\cimv2` (`Win32_PerfFormattedData_Counters_ThermalZoneInformation`).
pub(super) fn read_acpi_wmi_temps() -> (Option<f64>, Option<f64>) {
    let flags = WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0);
    for (namespace, query, name_col, temp_cols) in [
        (
            r"root\wmi",
            "SELECT InstanceName, CurrentTemperature FROM MSAcpi_ThermalZoneTemperature",
            w!("InstanceName"),
            [w!("CurrentTemperature"), w!("CurrentTemperature")],
        ),
        (
            r"root\cimv2",
            "SELECT Name, HighPrecisionTemperature, Temperature FROM Win32_PerfFormattedData_Counters_ThermalZoneInformation",
            w!("Name"),
            [w!("HighPrecisionTemperature"), w!("Temperature")],
        ),
    ] {
        let Some(services) = connect_wmi(namespace) else {
            continue;
        };
        // SAFETY: `services` is a valid WMI services proxy and the WQL query strings are valid BSTRs.
        let Ok(enumerator) =
            (unsafe { services.ExecQuery(&BSTR::from("WQL"), &BSTR::from(query), flags, None) })
        else {
            continue;
        };
        let mut cpu_preferred = None;
        let mut cpu_fallback = None;
        let mut chipset = None;
        loop {
            let mut objects = [None];
            let mut returned = 0u32;
            // SAFETY: `enumerator` is valid and out-buffers are initialized.
            let hr: HRESULT =
                unsafe { enumerator.Next(WMI_NEXT_TIMEOUT_MS, &mut objects, &mut returned) };
            if hr.is_err() || returned == 0 {
                break;
            }
            let Some(obj) = objects[0].take() else {
                break;
            };
            let mut name_var = VARIANT::default();
            // SAFETY: `obj` is a valid IWbemClassObject.
            let name = unsafe { obj.Get(name_col, 0, &mut name_var, None, None) }
                .ok()
                .and_then(|()| BSTR::try_from(&name_var).ok())
                .map(|s| s.to_string())
                .unwrap_or_default();
            for col in temp_cols {
                let mut val_var = VARIANT::default();
                // SAFETY: `obj` is a valid IWbemClassObject.
                if let Some(raw) = unsafe { obj.Get(col, 0, &mut val_var, None, None) }
                    .ok()
                    .and_then(|()| variant_to_f64(&val_var))
                    && kelvin_to_celsius(raw).is_some()
                {
                    accumulate_thermal_zone(
                        &name,
                        raw,
                        &mut cpu_preferred,
                        &mut cpu_fallback,
                        &mut chipset,
                    );
                    break;
                }
            }
        }
        let cpu = cpu_preferred.or(cpu_fallback);
        if cpu.is_some() || chipset.is_some() {
            return (cpu, chipset);
        }
    }
    (None, None)
}

fn read_hwm_wmi() -> (Option<f64>, Option<f64>, Option<f64>) {
    for namespace in [r"root\LibreHardwareMonitor", r"root\OpenHardwareMonitor"] {
        let Some(services) = connect_wmi(namespace) else {
            continue;
        };
        if let Some(temps) = query_hwm_sensors(&services)
            && (temps.0.is_some() || temps.1.is_some() || temps.2.is_some())
        {
            return temps;
        }
    }
    (None, None, None)
}

fn query_hwm_sensors(services: &IWbemServices) -> Option<(Option<f64>, Option<f64>, Option<f64>)> {
    let flags = WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0);
    // SAFETY: `services` is a valid WMI services proxy and the WQL query strings are valid BSTRs.
    let enumerator = unsafe {
        services.ExecQuery(
            &BSTR::from("WQL"),
            &BSTR::from("SELECT Name, Parent, Value FROM Sensor WHERE SensorType = 'Temperature'"),
            flags,
            None,
        )
    }
    .ok()?;

    let mut cpu_preferred: Option<f64> = None;
    let mut cpu_fallback: Option<f64> = None;
    let mut gpu_preferred: Option<f64> = None;
    let mut gpu_fallback: Option<f64> = None;
    let mut chipset: Option<f64> = None;

    loop {
        let mut objects = [None];
        let mut returned = 0u32;
        // SAFETY: `enumerator` is a valid WMI enumerator and `objects`/`returned` are valid out-buffers.
        let hr: HRESULT =
            unsafe { enumerator.Next(WMI_NEXT_TIMEOUT_MS, &mut objects, &mut returned) };
        if hr.is_err() || returned == 0 {
            break;
        }
        let Some(obj) = objects[0].take() else {
            break;
        };

        let mut name_var = VARIANT::default();
        let mut parent_var = VARIANT::default();
        let mut value_var = VARIANT::default();

        // SAFETY: `obj` is a valid IWbemClassObject and each `VARIANT` out-pointer is initialized.
        let name = unsafe { obj.Get(w!("Name"), 0, &mut name_var, None, None) }
            .ok()
            .and_then(|()| BSTR::try_from(&name_var).ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        // SAFETY: `obj` is a valid IWbemClassObject and `parent_var` is an initialized out-pointer.
        let parent = unsafe { obj.Get(w!("Parent"), 0, &mut parent_var, None, None) }
            .ok()
            .and_then(|()| BSTR::try_from(&parent_var).ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        // SAFETY: `obj` is a valid IWbemClassObject and `value_var` is an initialized out-pointer.
        let value = unsafe { obj.Get(w!("Value"), 0, &mut value_var, None, None) }
            .ok()
            .and_then(|()| f64::try_from(&value_var).ok());

        let Some(value) = value else {
            continue;
        };
        match classify_hwm_sensor(&name, &parent, value) {
            Some((HwmSensorKind::Cpu, true)) => {
                cpu_preferred = Some(cpu_preferred.map_or(value, |cur| cur.max(value)));
            }
            Some((HwmSensorKind::Cpu, false)) => {
                cpu_fallback = Some(cpu_fallback.map_or(value, |cur| cur.max(value)));
            }
            Some((HwmSensorKind::Gpu, true)) => {
                gpu_preferred = Some(gpu_preferred.map_or(value, |cur| cur.max(value)));
            }
            Some((HwmSensorKind::Gpu, false)) => {
                gpu_fallback = Some(gpu_fallback.map_or(value, |cur| cur.max(value)));
            }
            Some((HwmSensorKind::Chipset, _)) => {
                chipset = Some(chipset.map_or(value, |cur| cur.max(value)));
            }
            None => {}
        }
    }

    Some((
        cpu_preferred.or(cpu_fallback),
        gpu_preferred.or(gpu_fallback),
        chipset,
    ))
}

fn read_d3dkmt_gpu_temp() -> Option<f64> {
    const KMTQAITYPE_ADAPTERPERFDATA: u32 = 62;
    const STATUS_BUFFER_TOO_SMALL: i32 = 0xC000_0023u32 as i32;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Luid {
        low_part: u32,
        high_part: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct D3dkmtAdapterInfo {
        h_adapter: u32,
        adapter_luid: Luid,
        num_of_sources: u32,
        b_precise_present_regions_preferred: i32,
    }

    #[repr(C)]
    struct D3dkmtEnumAdapters2 {
        num_adapters: u32,
        p_adapters: *mut D3dkmtAdapterInfo,
    }

    #[repr(C)]
    struct D3dkmtQueryAdapterInfo {
        h_adapter: u32,
        kind: u32,
        p_private_driver_data: *mut c_void,
        private_driver_data_size: u32,
    }

    #[repr(C)]
    struct D3dkmtCloseAdapter {
        h_adapter: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct D3dkmtAdapterPerfdata {
        physical_adapter_index: u32,
        memory_frequency: u64,
        max_memory_frequency: u64,
        max_memory_frequency_oc: u64,
        memory_bandwidth: u64,
        pcie_bandwidth: u64,
        fan_rpm: u32,
        power: u32,
        temperature: u32,
        power_state_override: u8,
    }

    const _: () = assert!(size_of::<D3dkmtAdapterPerfdata>() == 64);

    type EnumAdapters2Fn = unsafe extern "system" fn(*mut D3dkmtEnumAdapters2) -> i32;
    type QueryAdapterInfoFn = unsafe extern "system" fn(*const D3dkmtQueryAdapterInfo) -> i32;
    type CloseAdapterFn = unsafe extern "system" fn(*const D3dkmtCloseAdapter) -> i32;

    struct AdapterHandle {
        handle: u32,
        close: CloseAdapterFn,
    }

    impl Drop for AdapterHandle {
        fn drop(&mut self) {
            // SAFETY: `self.handle` was opened by `D3DKMTEnumAdapters2` and is closed once here.
            let _ = unsafe {
                (self.close)(&D3dkmtCloseAdapter {
                    h_adapter: self.handle,
                })
            };
        }
    }

    type FarProc = unsafe extern "system" fn() -> isize;
    // SAFETY: `gdi32.dll` is loaded in this process; the resolved symbols match the documented D3DKMT ABI.
    let (enum_adapters2, query_adapter_info, close_adapter) = unsafe {
        let gdi32 = GetModuleHandleW(w!("gdi32.dll")).ok()?;
        let enum_adapters2 = std::mem::transmute::<FarProc, EnumAdapters2Fn>(GetProcAddress(
            gdi32,
            s!("D3DKMTEnumAdapters2"),
        )?);
        let query_adapter_info = std::mem::transmute::<FarProc, QueryAdapterInfoFn>(
            GetProcAddress(gdi32, s!("D3DKMTQueryAdapterInfo"))?,
        );
        let close_adapter = std::mem::transmute::<FarProc, CloseAdapterFn>(GetProcAddress(
            gdi32,
            s!("D3DKMTCloseAdapter"),
        )?);
        (enum_adapters2, query_adapter_info, close_adapter)
    };

    let mut enum_args = D3dkmtEnumAdapters2 {
        num_adapters: 0,
        p_adapters: ptr::null_mut(),
    };
    // SAFETY: Null `p_adapters` queries the adapter count into `enum_args.num_adapters`.
    let status = unsafe { enum_adapters2(&mut enum_args) };
    if (status != 0 && status != STATUS_BUFFER_TOO_SMALL) || enum_args.num_adapters == 0 {
        return None;
    }
    let count = enum_args.num_adapters.min(64) as usize;
    let mut adapters = vec![D3dkmtAdapterInfo::default(); count];
    enum_args.num_adapters = count as u32;
    enum_args.p_adapters = adapters.as_mut_ptr();
    // SAFETY: `adapters` has capacity for `enum_args.num_adapters` entries.
    if unsafe { enum_adapters2(&mut enum_args) } != 0 {
        return None;
    }

    let valid_count = (enum_args.num_adapters as usize).min(adapters.len());
    let handles: Vec<AdapterHandle> = adapters[..valid_count]
        .iter()
        .map(|adapter| AdapterHandle {
            handle: adapter.h_adapter,
            close: close_adapter,
        })
        .collect();

    let mut max_temp: Option<f64> = None;
    for adapter in handles {
        let mut perf = D3dkmtAdapterPerfdata::default();
        let query = D3dkmtQueryAdapterInfo {
            h_adapter: adapter.handle,
            kind: KMTQAITYPE_ADAPTERPERFDATA,
            p_private_driver_data: (&mut perf as *mut D3dkmtAdapterPerfdata).cast(),
            private_driver_data_size: size_of::<D3dkmtAdapterPerfdata>() as u32,
        };
        // SAFETY: `adapter.handle` is valid and `perf` matches the 64-byte `D3DKMT_ADAPTER_PERFDATA` layout.
        if unsafe { query_adapter_info(&query) } == 0 && perf.temperature > 0 {
            let celsius = f64::from(perf.temperature) / 10.0;
            if celsius.is_finite() && (1.0..=150.0).contains(&celsius) {
                max_temp = Some(max_temp.map_or(celsius, |cur| cur.max(celsius)));
            }
        }
    }
    max_temp
}

enum LazyVendor<T> {
    Unloaded,
    Loaded(T),
    Unavailable,
}

impl<T> LazyVendor<T> {
    fn get_or_init(&mut self, init: impl FnOnce() -> Option<T>) -> Option<&T> {
        if matches!(self, Self::Unloaded) {
            *self = match init() {
                Some(value) => Self::Loaded(value),
                None => Self::Unavailable,
            };
        }
        match self {
            Self::Loaded(value) => Some(value),
            _ => None,
        }
    }
}

struct DynamicLibrary(HMODULE);

impl Drop for DynamicLibrary {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was loaded by `LoadLibraryW` and is freed once here.
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }
}

const ADL_OK: i32 = 0;
const ADL_MAX_PATH: usize = 256;
const ADL_VENDOR_AMD: i32 = 0x1002;
const ADL_PMLOG_MAX_SENSORS: usize = 256;
const ADL_ODN_TEMPERATURE_EDGE: i32 = 1;
const PMLOG_TEMPERATURE_EDGE: usize = 8;
const PMLOG_TEMPERATURE_HOTSPOT: usize = 27;
const PMLOG_TEMPERATURE_GFX: usize = 28;
const PMLOG_TEMPERATURE_SOC: usize = 29;

#[repr(C)]
#[derive(Clone, Copy)]
struct AdlAdapterInfo {
    size: i32,
    adapter_index: i32,
    udid: [u8; ADL_MAX_PATH],
    bus_number: i32,
    device_number: i32,
    function_number: i32,
    vendor_id: i32,
    adapter_name: [u8; ADL_MAX_PATH],
    display_name: [u8; ADL_MAX_PATH],
    present: i32,
    exist: i32,
    driver_path: [u8; ADL_MAX_PATH],
    driver_path_ext: [u8; ADL_MAX_PATH],
    pnp_string: [u8; ADL_MAX_PATH],
    os_display_index: i32,
}

impl Default for AdlAdapterInfo {
    fn default() -> Self {
        // SAFETY: `AdlAdapterInfo` consists purely of integer and byte-array fields.
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AdlSingleSensorData {
    supported: i32,
    value: i32,
}

#[repr(C)]
struct AdlPmLogDataOutput {
    size: i32,
    sensors: [AdlSingleSensorData; ADL_PMLOG_MAX_SENSORS],
}

#[repr(C)]
#[derive(Default)]
struct AdlTemperature {
    size: i32,
    temperature: i32,
}

type AdlAllocFn = unsafe extern "C" fn(i32) -> *mut c_void;
type Adl2CreateFn = unsafe extern "C" fn(AdlAllocFn, i32, *mut *mut c_void) -> i32;
type Adl2DestroyFn = unsafe extern "C" fn(*mut c_void) -> i32;
type Adl2NumAdaptersFn = unsafe extern "C" fn(*mut c_void, *mut i32) -> i32;
type Adl2AdapterInfoFn = unsafe extern "C" fn(*mut c_void, *mut AdlAdapterInfo, i32) -> i32;
type Adl2PmLogFn = unsafe extern "C" fn(*mut c_void, i32, *mut AdlPmLogDataOutput) -> i32;
type Adl2OdnTempFn = unsafe extern "C" fn(*mut c_void, i32, i32, *mut i32) -> i32;
type Adl2Od5TempFn = unsafe extern "C" fn(*mut c_void, i32, i32, *mut AdlTemperature) -> i32;

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
}

unsafe extern "C" fn adl_malloc(size: i32) -> *mut c_void {
    if size <= 0 {
        return ptr::null_mut();
    }
    // SAFETY: Standard C runtime allocation as required by the AMD ADL2 memory callback ABI.
    unsafe { malloc(size as usize) }
}

struct AmdAdl {
    _lib: DynamicLibrary,
    context: *mut c_void,
    destroy: Adl2DestroyFn,
    pmlog: Option<Adl2PmLogFn>,
    odn_temp: Option<Adl2OdnTempFn>,
    od5_temp: Option<Adl2Od5TempFn>,
    adapters: Vec<i32>,
}

impl Drop for AmdAdl {
    fn drop(&mut self) {
        if !self.context.is_null() {
            // SAFETY: `self.context` was created by `ADL2_Main_Control_Create` and is destroyed once here.
            let _ = unsafe { (self.destroy)(self.context) };
        }
    }
}

impl AmdAdl {
    fn open() -> Option<Self> {
        // SAFETY: Dynamically loads AMD's user-mode Display Library when an AMD GPU driver is installed.
        let module = unsafe { LoadLibraryW(w!("atiadlxx.dll")).ok()? };
        let lib = DynamicLibrary(module);

        // SAFETY: Symbols resolved from `atiadlxx.dll` match the documented ADL2 C ABI.
        let (create, destroy, num_adapters, adapter_info, pmlog, odn_temp, od5_temp) = unsafe {
            let create: Adl2CreateFn =
                std::mem::transmute(GetProcAddress(lib.0, s!("ADL2_Main_Control_Create"))?);
            let destroy: Adl2DestroyFn =
                std::mem::transmute(GetProcAddress(lib.0, s!("ADL2_Main_Control_Destroy"))?);
            let num_adapters: Adl2NumAdaptersFn = std::mem::transmute(GetProcAddress(
                lib.0,
                s!("ADL2_Adapter_NumberOfAdapters_Get"),
            )?);
            let adapter_info: Adl2AdapterInfoFn =
                std::mem::transmute(GetProcAddress(lib.0, s!("ADL2_Adapter_AdapterInfo_Get"))?);
            let pmlog = GetProcAddress(lib.0, s!("ADL2_New_QueryPMLogData_Get")).map(|p| {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Adl2PmLogFn>(p)
            });
            let odn_temp = GetProcAddress(lib.0, s!("ADL2_OverdriveN_Temperature_Get")).map(|p| {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Adl2OdnTempFn>(p)
            });
            let od5_temp = GetProcAddress(lib.0, s!("ADL2_Overdrive5_Temperature_Get")).map(|p| {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Adl2Od5TempFn>(p)
            });
            (
                create,
                destroy,
                num_adapters,
                adapter_info,
                pmlog,
                odn_temp,
                od5_temp,
            )
        };

        let mut context = ptr::null_mut();
        // SAFETY: `create` initializes an ADL2 context using the standard `adl_malloc` callback.
        if unsafe { create(adl_malloc, 1, &mut context) } != ADL_OK || context.is_null() {
            return None;
        }
        let mut adl = Self {
            _lib: lib,
            context,
            destroy,
            pmlog,
            odn_temp,
            od5_temp,
            adapters: Vec::new(),
        };

        let mut count = 0i32;
        // SAFETY: `adl.context` is valid; retrieves the adapter count.
        if unsafe { num_adapters(adl.context, &mut count) } != ADL_OK || count <= 0 {
            return None;
        }
        let count = (count as usize).min(64);
        let mut infos = vec![AdlAdapterInfo::default(); count];
        let byte_size = (count * size_of::<AdlAdapterInfo>()) as i32;
        // SAFETY: `infos` has capacity for `byte_size` bytes of `AdlAdapterInfo`.
        if unsafe { adapter_info(adl.context, infos.as_mut_ptr(), byte_size) } != ADL_OK {
            return None;
        }

        let mut seen_pci = BTreeSet::new();
        for info in infos {
            if info.vendor_id == ADL_VENDOR_AMD
                && info.exist != 0
                && seen_pci.insert((info.bus_number, info.device_number, info.function_number))
            {
                adl.adapters.push(info.adapter_index);
            }
        }
        (!adl.adapters.is_empty()).then_some(adl)
    }

    fn read(&self) -> Option<f64> {
        let mut max_temp: Option<f64> = None;
        for &index in &self.adapters {
            let temp = self
                .read_pmlog(index)
                .or_else(|| self.read_odn(index))
                .or_else(|| self.read_od5(index));
            if let Some(celsius) = temp {
                max_temp = Some(max_temp.map_or(celsius, |cur| cur.max(celsius)));
            }
        }
        max_temp
    }

    fn read_pmlog(&self, adapter_index: i32) -> Option<f64> {
        let pmlog = self.pmlog?;
        let mut out = AdlPmLogDataOutput {
            size: size_of::<AdlPmLogDataOutput>() as i32,
            sensors: [AdlSingleSensorData::default(); ADL_PMLOG_MAX_SENSORS],
        };
        // SAFETY: `self.context` is valid and `out.size` matches `AdlPmLogDataOutput`.
        if unsafe { pmlog(self.context, adapter_index, &mut out) } != ADL_OK {
            return None;
        }
        for sensor_idx in [
            PMLOG_TEMPERATURE_EDGE,
            PMLOG_TEMPERATURE_GFX,
            PMLOG_TEMPERATURE_HOTSPOT,
            PMLOG_TEMPERATURE_SOC,
        ] {
            let sensor = out.sensors[sensor_idx];
            if sensor.supported != 0 {
                let celsius = f64::from(sensor.value);
                if (1.0..=150.0).contains(&celsius) {
                    return Some(celsius);
                }
            }
        }
        None
    }

    fn read_odn(&self, adapter_index: i32) -> Option<f64> {
        let odn_temp = self.odn_temp?;
        let mut raw = 0i32;
        // SAFETY: `self.context` is valid and `raw` receives millidegrees Celsius.
        if unsafe {
            odn_temp(
                self.context,
                adapter_index,
                ADL_ODN_TEMPERATURE_EDGE,
                &mut raw,
            )
        } != ADL_OK
        {
            return None;
        }
        let celsius = f64::from(raw) / 1000.0;
        (1.0..=150.0).contains(&celsius).then_some(celsius)
    }

    fn read_od5(&self, adapter_index: i32) -> Option<f64> {
        let od5_temp = self.od5_temp?;
        let mut temp = AdlTemperature {
            size: size_of::<AdlTemperature>() as i32,
            temperature: 0,
        };
        // SAFETY: `self.context` is valid and `temp.size` matches `AdlTemperature`.
        if unsafe { od5_temp(self.context, adapter_index, 0, &mut temp) } != ADL_OK {
            return None;
        }
        let celsius = f64::from(temp.temperature) / 1000.0;
        (1.0..=150.0).contains(&celsius).then_some(celsius)
    }
}

type NvmlInitFn = unsafe extern "C" fn() -> i32;
type NvmlShutdownFn = unsafe extern "C" fn() -> i32;
type NvmlDeviceCountFn = unsafe extern "C" fn(*mut u32) -> i32;
type NvmlDeviceHandleFn = unsafe extern "C" fn(u32, *mut *mut c_void) -> i32;
type NvmlDeviceTempFn = unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32;

struct NvidiaNvml {
    _lib: DynamicLibrary,
    shutdown: NvmlShutdownFn,
    device_count: NvmlDeviceCountFn,
    device_handle: NvmlDeviceHandleFn,
    device_temp: NvmlDeviceTempFn,
}

impl Drop for NvidiaNvml {
    fn drop(&mut self) {
        // SAFETY: Matches the single successful `nvmlInit_v2` call in `NvidiaNvml::open`.
        let _ = unsafe { (self.shutdown)() };
    }
}

impl NvidiaNvml {
    fn open() -> Option<Self> {
        // SAFETY: Dynamically loads NVIDIA's user-mode NVML library if installed.
        let module = unsafe { LoadLibraryW(w!("nvml.dll")).ok()? };
        let lib = DynamicLibrary(module);

        // SAFETY: Symbols resolved from `nvml.dll` match the documented NVML C ABI.
        let (init, shutdown, device_count, device_handle, device_temp) = unsafe {
            let init: NvmlInitFn = std::mem::transmute(GetProcAddress(lib.0, s!("nvmlInit_v2"))?);
            let shutdown: NvmlShutdownFn =
                std::mem::transmute(GetProcAddress(lib.0, s!("nvmlShutdown"))?);
            let device_count: NvmlDeviceCountFn =
                std::mem::transmute(GetProcAddress(lib.0, s!("nvmlDeviceGetCount_v2"))?);
            let device_handle: NvmlDeviceHandleFn =
                std::mem::transmute(GetProcAddress(lib.0, s!("nvmlDeviceGetHandleByIndex_v2"))?);
            let device_temp: NvmlDeviceTempFn =
                std::mem::transmute(GetProcAddress(lib.0, s!("nvmlDeviceGetTemperature"))?);
            (init, shutdown, device_count, device_handle, device_temp)
        };

        // SAFETY: Initializes NVML for this process; cleaned up in `Drop`.
        if unsafe { init() } != 0 {
            return None;
        }
        Some(Self {
            _lib: lib,
            shutdown,
            device_count,
            device_handle,
            device_temp,
        })
    }

    fn read(&self) -> Option<f64> {
        let mut count = 0u32;
        // SAFETY: NVML is initialized for the lifetime of `self`.
        if unsafe { (self.device_count)(&mut count) } != 0 {
            return None;
        }
        let mut max_temp: Option<f64> = None;
        for idx in 0..count.min(16) {
            let mut handle = ptr::null_mut();
            let mut temp = 0u32;
            // SAFETY: Queries NVML device handle `idx` while NVML is initialized.
            let got_handle = unsafe { (self.device_handle)(idx, &mut handle) } == 0;
            if got_handle && !handle.is_null() {
                // SAFETY: `handle` is a valid NVML device handle; sensor `0` is `NVML_TEMPERATURE_GPU`.
                if unsafe { (self.device_temp)(handle, 0, &mut temp) } == 0 {
                    let celsius = f64::from(temp);
                    if (1.0..=150.0).contains(&celsius) {
                        max_temp = Some(max_temp.map_or(celsius, |cur| cur.max(celsius)));
                    }
                }
            }
        }
        max_temp
    }
}
