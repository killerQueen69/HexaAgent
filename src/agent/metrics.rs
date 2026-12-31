//! Low-overhead host metrics. Unsupported sensors are reported as `None`.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod apple_smc;
#[cfg(target_os = "windows")]
pub(super) mod windows_pawnio;
#[cfg(target_os = "windows")]
mod windows_temps;

#[cfg(target_os = "linux")]
use std::fs;
use std::{collections::BTreeMap, path::Path, time::Instant};
use sysinfo::{Components, Disks, System};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DiskMetrics {
    pub(crate) usage_percent: f64,
    pub(crate) used_gb: f64,
    pub(crate) free_gb: f64,
    pub(crate) total_gb: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct MetricsSample {
    pub(crate) values: [Option<f64>; 8],
    pub(crate) disks: BTreeMap<String, DiskMetrics>,
    pub(crate) ac_power: Option<bool>,
    pub(crate) battery_charging: Option<bool>,
    pub(crate) lid_open: Option<bool>,
}

pub(super) struct Metrics {
    system: System,
    components: Components,
    disks: Disks,
    last_cpu_refresh: Instant,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    smc: Option<apple_smc::Temperatures>,
    #[cfg(target_os = "windows")]
    gpu: WindowsGpu,
    #[cfg(target_os = "windows")]
    temps: windows_temps::WindowsTemperatures,
    #[cfg(target_os = "windows")]
    lid: WindowsLidState,
}

impl Default for Metrics {
    fn default() -> Self {
        let mut system = System::new();
        // Prime the CPU delta so the first scheduled read is useful too.
        system.refresh_cpu_usage();
        let last_cpu_refresh = Instant::now();
        Self {
            system,
            components: Components::new_with_refreshed_list(),
            disks: Disks::new_with_refreshed_list(),
            last_cpu_refresh,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            smc: apple_smc::Temperatures::open(),
            #[cfg(target_os = "windows")]
            gpu: WindowsGpu::new(),
            #[cfg(target_os = "windows")]
            temps: windows_temps::WindowsTemperatures::new(),
            #[cfg(target_os = "windows")]
            lid: WindowsLidState::new(),
        }
    }
}

impl Metrics {
    pub(super) fn read(&mut self) -> MetricsSample {
        let remaining =
            sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.saturating_sub(self.last_cpu_refresh.elapsed());
        if !remaining.is_zero() {
            std::thread::sleep(remaining);
        }
        self.system.refresh_cpu_usage();
        self.last_cpu_refresh = Instant::now();
        self.system.refresh_memory();
        self.components.refresh();
        self.disks.refresh_list();

        let cpu = f64::from(self.system.global_cpu_info().cpu_usage());
        let cpu_temp = self
            .components
            .iter()
            .filter(|sensor| {
                let label = sensor.label().to_ascii_lowercase();
                let cpu_labels: &[&str] = if cfg!(target_os = "macos") {
                    &["cpu", "pacc mtr", "eacc mtr"]
                } else {
                    &["cpu", "package", "core", "tctl", "tdie", "soc", "processor"]
                };
                cpu_labels.iter().any(|needle| label.contains(needle))
            })
            .map(|sensor| f64::from(sensor.temperature()))
            .find(|value| {
                (0.0..=150.0).contains(value) && (!cfg!(target_os = "macos") || *value > 0.0)
            });
        #[cfg(target_os = "windows")]
        let cpu_temp = cpu_temp.or_else(|| {
            self.components
                .iter()
                .map(|sensor| f64::from(sensor.temperature()))
                .filter(|value| value.is_finite() && (1.0..=150.0).contains(value))
                .reduce(f64::max)
        });
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let chip_temp = self
            .components
            .iter()
            .filter(|sensor| is_apple_pmu_die_sensor(sensor.label()))
            .map(|sensor| f64::from(sensor.temperature()))
            .filter(|value| value.is_finite() && (0.0..=150.0).contains(value))
            .reduce(f64::max);
        #[cfg(any(
            target_os = "linux",
            all(target_os = "macos", not(target_arch = "aarch64"))
        ))]
        let chip_temp = self
            .components
            .iter()
            .filter(|sensor| {
                let label = sensor.label().to_ascii_lowercase();
                ["pch", "chipset", "platform", "systin", "motherboard"]
                    .iter()
                    .any(|needle| label.contains(needle))
            })
            .map(|sensor| f64::from(sensor.temperature()))
            .filter(|value| value.is_finite() && (0.0..=150.0).contains(value))
            .reduce(f64::max);
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        let chip_temp = None;

        let total_memory = self.system.total_memory();
        let memory = (total_memory > 0)
            .then(|| percent(self.system.used_memory() as f64, total_memory as f64))
            .flatten();

        let root = system_mount();
        let disk = self
            .disks
            .iter()
            .find(|disk| disk.mount_point() == root)
            .and_then(|disk| {
                let total = disk.total_space();
                (total > 0)
                    .then(|| {
                        percent(
                            total.saturating_sub(disk.available_space()) as f64,
                            total as f64,
                        )
                    })
                    .flatten()
            });
        let disks = collect_disk_metrics(self.disks.iter().map(|d| {
            (
                d.mount_point().to_string_lossy(),
                d.file_system().to_string_lossy(),
                d.total_space(),
                d.available_space(),
            )
        }));

        #[cfg(target_os = "windows")]
        let (cpu_temp, gpu_usage, gpu_temp, chip_temp) = {
            let (win_cpu, win_gpu, win_chipset) = self.temps.read();
            (win_cpu.or(cpu_temp), self.gpu.read(), win_gpu, win_chipset)
        };
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let (gpu_usage, gpu_temp) = gpu_metrics();
        #[cfg(target_os = "macos")]
        let (gpu_usage, gpu_temp) = (
            macos_gpu_usage(),
            self.components
                .iter()
                .filter(|sensor| sensor.label().to_ascii_lowercase().contains("gpu"))
                .map(|sensor| f64::from(sensor.temperature()))
                .filter(|value| *value > 0.0 && *value <= 150.0)
                .reduce(f64::max),
        );
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let (cpu_temp, gpu_temp) = if cpu_temp.is_none() || gpu_temp.is_none() {
            let (smc_cpu, smc_gpu) = self.smc.as_ref().map_or((None, None), |smc| smc.read());
            (cpu_temp.or(smc_cpu), gpu_temp.or(smc_gpu))
        } else {
            (cpu_temp, gpu_temp)
        };
        let (battery, ac_power, battery_charging) = power_source_status();
        #[cfg(target_os = "windows")]
        let lid_open = self.lid.read();
        #[cfg(not(target_os = "windows"))]
        let lid_open = lid_open();
        MetricsSample {
            values: [
                percent(cpu, 100.0),
                cpu_temp,
                gpu_usage,
                gpu_temp,
                memory,
                disk,
                battery,
                // Apple Silicon PMU die sensor on ARM Macs; chipset temperature on other platforms.
                chip_temp,
            ],
            disks,
            ac_power,
            battery_charging,
            lid_open,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HwmSensorKind {
    Cpu,
    Gpu,
    Chipset,
}

#[allow(dead_code)]
pub(super) fn decode_amd_zen_temp(raw: u32, cpu_brand: &str) -> Option<f64> {
    const F17H_TEMP_RANGE_SEL_MASK: u32 = 0x80000;
    const F17H_TEMP_TJ_SEL_MASK: u32 = 0x30000;

    let temp_offset_flag = (raw & F17H_TEMP_RANGE_SEL_MASK) != 0
        || (raw & F17H_TEMP_TJ_SEL_MASK) == F17H_TEMP_TJ_SEL_MASK;
    let mut celsius = f64::from(raw >> 21) * 0.125;
    if temp_offset_flag {
        celsius -= 49.0;
    }
    let model_offset = if cpu_brand.contains("1600X")
        || cpu_brand.contains("1700X")
        || cpu_brand.contains("1800X")
    {
        -20.0
    } else if cpu_brand.contains("Threadripper 19") || cpu_brand.contains("Threadripper 29") {
        -27.0
    } else if cpu_brand.contains("2700X") {
        -10.0
    } else {
        0.0
    };
    celsius += model_offset;
    (celsius.is_finite() && (1.0..=150.0).contains(&celsius)).then_some(celsius)
}

#[allow(dead_code)]
pub(super) fn decode_intel_tj_max(msr_temperature_target: u64) -> f64 {
    let target = ((msr_temperature_target >> 16) & 0xFF) as f64;
    if (50.0..=125.0).contains(&target) {
        target
    } else {
        100.0
    }
}

#[allow(dead_code)]
pub(super) fn decode_intel_therm_status(msr_status: u64, tj_max: f64) -> Option<f64> {
    if (msr_status & (1 << 31)) == 0 {
        return None;
    }
    let digital_readout = ((msr_status >> 16) & 0x7F) as f64;
    let celsius = tj_max - digital_readout;
    (celsius.is_finite() && (1.0..=150.0).contains(&celsius)).then_some(celsius)
}

#[allow(dead_code)]
pub(super) fn decode_intel_package_therm_status(msr_status: u64, tj_max: f64) -> Option<f64> {
    // IA32_PACKAGE_THERM_STATUS (0x1B1) has no bit-31 reading-valid flag; bit 31 is reserved (0).
    if msr_status == 0 {
        return None;
    }
    let digital_readout = ((msr_status >> 16) & 0x7F) as f64;
    let celsius = tj_max - digital_readout;
    (celsius.is_finite() && (1.0..=150.0).contains(&celsius)).then_some(celsius)
}

#[allow(dead_code)]
pub(super) fn decode_intel_pch_temp(raw: u64, route: u64) -> Option<f64> {
    const LEGACY_TEMP_MASK: u64 = 0x1FF;
    const MODERN_TEMP_VALID: u64 = 0x200;
    const MODERN_TEMP_MASK: u64 = 0x1FF;

    let celsius = match route {
        1 => {
            let value = raw & LEGACY_TEMP_MASK;
            if value == 0 || value == LEGACY_TEMP_MASK {
                return None;
            }
            (value as f64) * 0.5 - 50.0
        }
        2 => {
            let value = raw & MODERN_TEMP_MASK;
            if (raw & MODERN_TEMP_VALID) == 0 || value == 0 || value == MODERN_TEMP_MASK {
                return None;
            }
            value as f64
        }
        _ => return None,
    };
    (celsius.is_finite() && (1.0..=150.0).contains(&celsius)).then_some(celsius)
}

#[allow(dead_code)]
pub(super) fn encode_sensor_sample(cpu: Option<f64>, chipset: Option<f64>) -> [u8; 16] {
    let mut buf = [0u8; 16];
    buf[..8].copy_from_slice(&cpu.unwrap_or(f64::NAN).to_le_bytes());
    buf[8..].copy_from_slice(&chipset.unwrap_or(f64::NAN).to_le_bytes());
    buf
}

#[allow(dead_code)]
pub(super) fn decode_sensor_sample(buf: &[u8; 16]) -> (Option<f64>, Option<f64>) {
    let parse = |slice: [u8; 8]| {
        let value = f64::from_le_bytes(slice);
        (value.is_finite() && (1.0..=150.0).contains(&value)).then_some(value)
    };
    (
        parse(buf[..8].try_into().unwrap_or([0; 8])),
        parse(buf[8..].try_into().unwrap_or([0; 8])),
    )
}

#[allow(dead_code)]
pub(super) fn kelvin_to_celsius(raw: f64) -> Option<f64> {
    if !raw.is_finite() {
        return None;
    }
    let celsius = if raw > 1000.0 {
        raw / 10.0 - 273.15
    } else {
        raw - 273.15
    };
    (celsius.is_finite() && (1.0..=150.0).contains(&celsius)).then_some(celsius)
}

#[allow(dead_code)]
pub(super) fn classify_hwm_sensor(
    name: &str,
    parent: &str,
    value: f64,
) -> Option<(HwmSensorKind, bool)> {
    if !value.is_finite() || !(1.0..=150.0).contains(&value) {
        return None;
    }
    let name_l = name.to_ascii_lowercase();
    let parent_l = parent.to_ascii_lowercase();
    if parent_l.contains("cpu") || name_l.contains("cpu") {
        let preferred = ["package", "tctl", "tdie", "core average", "core max"]
            .iter()
            .any(|needle| name_l.contains(needle));
        return Some((HwmSensorKind::Cpu, preferred));
    }
    if parent_l.contains("gpu") || name_l.contains("gpu") {
        let preferred = name_l.contains("core") || name_l == "gpu";
        return Some((HwmSensorKind::Gpu, preferred));
    }
    if ["chipset", "pch", "motherboard", "mainboard", "system"]
        .iter()
        .any(|needle| name_l.contains(needle))
        || parent_l.contains("lpc")
    {
        return Some((HwmSensorKind::Chipset, true));
    }
    None
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(test, target_os = "macos")
))]
fn is_apple_pmu_die_sensor(label: &str) -> bool {
    label
        .strip_prefix("PMU tdie")
        .is_some_and(|index| !index.is_empty() && index.chars().all(|ch| ch.is_ascii_digit()))
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn percent(value: f64, total: f64) -> Option<f64> {
    (value.is_finite() && total.is_finite() && total > 0.0)
        .then(|| (value * 100.0 / total).clamp(0.0, 100.0))
}

fn collect_disk_metrics<'a, M, F, I>(entries: I) -> BTreeMap<String, DiskMetrics>
where
    M: AsRef<str> + 'a,
    F: AsRef<str> + 'a,
    I: IntoIterator<Item = (M, F, u64, u64)>,
{
    const GIB: f64 = 1_073_741_824.0;
    const IGNORED_FS: &[&str] = &[
        "tmpfs",
        "devtmpfs",
        "squashfs",
        "overlay",
        "proc",
        "sysfs",
        "cgroup",
        "cgroup2",
        "devfs",
        "autofs",
        "nsfs",
        "tracefs",
        "debugfs",
        "ramfs",
        "fuse.portal",
        "efivarfs",
    ];

    let mut out = BTreeMap::new();
    for (mount, fs, total, available) in entries {
        if total == 0 {
            continue;
        }
        let mount = mount.as_ref().trim();
        if mount.is_empty() {
            continue;
        }
        let fs_l = fs.as_ref().to_ascii_lowercase();
        if IGNORED_FS.iter().any(|ignored| fs_l == *ignored) {
            continue;
        }
        if mount.starts_with("/System/Volumes/")
            || mount.starts_with("/private/")
            || mount == "/boot/efi"
            || mount.starts_with("/snap/")
            || mount.starts_with("/run/")
            || mount.starts_with("/dev/")
            || mount.starts_with("/proc/")
            || mount.starts_with("/sys/")
        {
            continue;
        }
        let key = if mount == "/" {
            "/".to_owned()
        } else {
            mount.trim_end_matches(['\\', '/']).to_owned()
        };
        if key.is_empty() {
            continue;
        }
        let used = total.saturating_sub(available);
        let Some(usage) = percent(used as f64, total as f64) else {
            continue;
        };
        out.entry(key).or_insert(DiskMetrics {
            usage_percent: round1(usage),
            used_gb: round1(used as f64 / GIB),
            free_gb: round1(available as f64 / GIB),
            total_gb: round1(total as f64 / GIB),
        });
    }
    out
}

#[cfg(target_os = "windows")]
fn system_mount() -> &'static Path {
    Path::new("C:\\")
}

#[cfg(not(target_os = "windows"))]
fn system_mount() -> &'static Path {
    Path::new("/")
}

#[cfg(target_os = "linux")]
fn gpu_metrics() -> (Option<f64>, Option<f64>) {
    let Ok(cards) = fs::read_dir("/sys/class/drm") else {
        return (None, None);
    };
    let mut usage: Option<f64> = None;
    let mut temperature: Option<f64> = None;
    for card in cards.flatten() {
        let name = card.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("card") || !name[4..].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let device = card.path().join("device");
        if let Ok(value) = fs::read_to_string(device.join("gpu_busy_percent"))
            && let Ok(value) = value.trim().parse::<f64>()
            && (0.0..=100.0).contains(&value)
        {
            usage = Some(usage.map_or(value, |current| current.max(value)));
        }
        let Ok(hwmons) = fs::read_dir(device.join("hwmon")) else {
            continue;
        };
        for hwmon in hwmons.flatten() {
            let Ok(sensors) = fs::read_dir(hwmon.path()) else {
                continue;
            };
            for sensor in sensors.flatten() {
                let sensor_name = sensor.file_name();
                let sensor_name = sensor_name.to_string_lossy();
                if !sensor_name.starts_with("temp") || !sensor_name.ends_with("_input") {
                    continue;
                }
                let Ok(value) = fs::read_to_string(sensor.path()) else {
                    continue;
                };
                if let Ok(milli_celsius) = value.trim().parse::<f64>() {
                    let value = milli_celsius / 1000.0;
                    if value.is_finite() && (0.0..=150.0).contains(&value) {
                        temperature = Some(temperature.map_or(value, |current| current.max(value)));
                    }
                }
            }
        }
    }
    (usage, temperature)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn gpu_metrics() -> (Option<f64>, Option<f64>) {
    (None, None)
}

#[cfg(target_os = "macos")]
mod macos_ffi {
    use std::ffi::{CStr, c_char, c_void};

    pub(super) type CfRef = *const c_void;
    pub(super) type CfIndex = isize;
    pub(super) const CF_STRING_UTF8: u32 = 0x0800_0100;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        pub(super) fn IOServiceMatching(name: *const c_char) -> CfRef;
        pub(super) fn IOServiceGetMatchingService(port: u32, matching: CfRef) -> u32;
        pub(super) fn IOServiceGetMatchingServices(
            port: u32,
            matching: CfRef,
            iterator: *mut u32,
        ) -> i32;
        pub(super) fn IOIteratorNext(iterator: u32) -> u32;
        pub(super) fn IOObjectRelease(object: u32) -> i32;
        pub(super) fn IORegistryEntryCreateCFProperty(
            entry: u32,
            key: CfRef,
            allocator: CfRef,
            options: u32,
        ) -> CfRef;
        pub(super) fn IOPSCopyPowerSourcesInfo() -> CfRef;
        pub(super) fn IOPSCopyPowerSourcesList(info: CfRef) -> CfRef;
        pub(super) fn IOPSGetPowerSourceDescription(info: CfRef, source: CfRef) -> CfRef;
        pub(super) fn IOPSGetProvidingPowerSourceType(info: CfRef) -> CfRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub(super) fn CFRelease(value: CfRef);
        pub(super) fn CFArrayGetCount(array: CfRef) -> CfIndex;
        pub(super) fn CFArrayGetValueAtIndex(array: CfRef, index: CfIndex) -> CfRef;
        pub(super) fn CFDictionaryGetValue(dictionary: CfRef, key: CfRef) -> CfRef;
        pub(super) fn CFGetTypeID(value: CfRef) -> usize;
        pub(super) fn CFDictionaryGetTypeID() -> usize;
        pub(super) fn CFBooleanGetTypeID() -> usize;
        pub(super) fn CFBooleanGetValue(boolean: CfRef) -> u8;
        pub(super) fn CFStringGetTypeID() -> usize;
        pub(super) fn CFStringGetCString(
            string: CfRef,
            buffer: *mut c_char,
            buffer_size: CfIndex,
            encoding: u32,
        ) -> u8;
        pub(super) fn CFStringCreateWithCString(
            allocator: CfRef,
            value: *const c_char,
            encoding: u32,
        ) -> CfRef;
        pub(super) fn CFNumberGetTypeID() -> usize;
        pub(super) fn CFNumberGetValue(number: CfRef, kind: i32, value: *mut c_void) -> u8;
    }

    pub(super) unsafe fn cf_string_key(name: &CStr) -> CfRef {
        // SAFETY: `name` is a valid NUL-terminated UTF-8 string; caller owns and must release non-null result.
        unsafe { CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), CF_STRING_UTF8) }
    }

    // SAFETY: Caller passes a valid CFStringRef (or null).
    pub(super) unsafe fn cf_string_to_rust(value: CfRef) -> Option<String> {
        // SAFETY: Checked non-null and verified CFString type before reading.
        unsafe {
            if value.is_null() || CFGetTypeID(value) != CFStringGetTypeID() {
                return None;
            }
            let mut buf = [0_i8; 128];
            if CFStringGetCString(
                value,
                buf.as_mut_ptr(),
                buf.len() as CfIndex,
                CF_STRING_UTF8,
            ) == 0
            {
                return None;
            }
            CStr::from_ptr(buf.as_ptr())
                .to_str()
                .ok()
                .map(ToOwned::to_owned)
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_gpu_usage() -> Option<f64> {
    use macos_ffi::*;

    // IORegistry exposes Apple's driver-supplied Device Utilization % without a privileged call.
    // SAFETY: Returned IOKit objects are released after each snapshot; CF values are type-checked.
    unsafe {
        let statistics_key = cf_string_key(c"PerformanceStatistics");
        let utilization_key = cf_string_key(c"Device Utilization %");
        if statistics_key.is_null() || utilization_key.is_null() {
            if !statistics_key.is_null() {
                CFRelease(statistics_key);
            }
            if !utilization_key.is_null() {
                CFRelease(utilization_key);
            }
            return None;
        }
        let matching = IOServiceMatching(c"IOAccelerator".as_ptr());
        if matching.is_null() {
            CFRelease(statistics_key);
            CFRelease(utilization_key);
            return None;
        }
        let mut iterator = 0;
        if IOServiceGetMatchingServices(0, matching, &mut iterator) != 0 {
            CFRelease(statistics_key);
            CFRelease(utilization_key);
            return None;
        }

        let mut maximum = None;
        loop {
            let service = IOIteratorNext(iterator);
            if service == 0 {
                break;
            }
            let statistics =
                IORegistryEntryCreateCFProperty(service, statistics_key, std::ptr::null(), 0);
            let _ = IOObjectRelease(service);
            if statistics.is_null() {
                continue;
            }
            if CFGetTypeID(statistics) != CFDictionaryGetTypeID() {
                CFRelease(statistics);
                continue;
            }
            let value = CFDictionaryGetValue(statistics, utilization_key);
            if !value.is_null() && CFGetTypeID(value) == CFNumberGetTypeID() {
                let mut utilization = 0.0_f64;
                const CF_NUMBER_DOUBLE_TYPE: i32 = 13;
                if CFNumberGetValue(
                    value,
                    CF_NUMBER_DOUBLE_TYPE,
                    (&mut utilization as *mut f64).cast(),
                ) != 0
                    && utilization.is_finite()
                    && (0.0..=100.0).contains(&utilization)
                {
                    maximum =
                        Some(maximum.map_or(utilization, |current: f64| current.max(utilization)));
                }
            }
            CFRelease(statistics);
        }
        if iterator != 0 {
            let _ = IOObjectRelease(iterator);
        }
        CFRelease(statistics_key);
        CFRelease(utilization_key);
        maximum
    }
}

#[cfg(target_os = "windows")]
pub(super) struct PdhCounter {
    query: usize,
    counter: usize,
}

#[cfg(target_os = "windows")]
impl PdhCounter {
    pub(super) fn open(counter_path: &str) -> Option<Self> {
        use std::ffi::c_void;

        #[link(name = "pdh")]
        unsafe extern "system" {
            fn PdhOpenQueryW(source: *const u16, user_data: usize, query: *mut *mut c_void) -> u32;
            fn PdhAddEnglishCounterW(
                query: *mut c_void,
                path: *const u16,
                user_data: usize,
                counter: *mut *mut c_void,
            ) -> u32;
            fn PdhCloseQuery(query: *mut c_void) -> u32;
        }

        let mut query = std::ptr::null_mut();
        let mut counter = std::ptr::null_mut();
        let path: Vec<u16> = counter_path
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: PDH initializes handles through valid out-pointers; failed partial queries close.
        unsafe {
            if PdhOpenQueryW(std::ptr::null(), 0, &mut query) != 0 {
                return None;
            }
            if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) != 0 {
                let _ = PdhCloseQuery(query);
                return None;
            }
        }
        Some(Self {
            query: query as usize,
            counter: counter as usize,
        })
    }

    pub(super) fn read_items(&self) -> Vec<(String, f64)> {
        use std::{ffi::c_void, mem::size_of, slice};

        const PDH_MORE_DATA: u32 = 0x8000_07D2;
        const PDH_FMT_DOUBLE: u32 = 0x0000_0200;

        #[repr(C)]
        union PdhValueUnion {
            long_value: i32,
            double_value: f64,
            large_value: i64,
            ansi_string: *mut i8,
            wide_string: *mut u16,
        }
        #[repr(C)]
        struct PdhValue {
            status: u32,
            value: PdhValueUnion,
        }
        #[repr(C)]
        struct PdhValueItem {
            name: *mut u16,
            value: PdhValue,
        }

        #[link(name = "pdh")]
        unsafe extern "system" {
            fn PdhCollectQueryData(query: *mut c_void) -> u32;
            fn PdhGetFormattedCounterArrayW(
                counter: *mut c_void,
                format: u32,
                buffer_size: *mut u32,
                item_count: *mut u32,
                items: *mut PdhValueItem,
            ) -> u32;
        }

        // SAFETY: Handles came from PDH and the output buffer is aligned and sized as requested.
        unsafe {
            if PdhCollectQueryData(self.query as *mut c_void) != 0 {
                return Vec::new();
            }
            let mut bytes = 0;
            let mut count = 0;
            if PdhGetFormattedCounterArrayW(
                self.counter as *mut c_void,
                PDH_FMT_DOUBLE,
                &mut bytes,
                &mut count,
                std::ptr::null_mut(),
            ) != PDH_MORE_DATA
                || bytes < size_of::<PdhValueItem>() as u32
                || bytes > 4 * 1024 * 1024
            {
                return Vec::new();
            }
            let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
            if PdhGetFormattedCounterArrayW(
                self.counter as *mut c_void,
                PDH_FMT_DOUBLE,
                &mut bytes,
                &mut count,
                buffer.as_mut_ptr().cast(),
            ) != 0
            {
                return Vec::new();
            }
            let allocated = buffer.len() * size_of::<usize>();
            if count as usize > allocated / size_of::<PdhValueItem>() {
                return Vec::new();
            }
            let items =
                slice::from_raw_parts(buffer.as_ptr().cast::<PdhValueItem>(), count as usize);
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if !matches!(item.value.status, 0 | 1) {
                    continue;
                }
                let value = item.value.value.double_value;
                if !value.is_finite() {
                    continue;
                }
                let start = item.name as usize;
                let end = buffer.as_ptr() as usize + allocated;
                if start < buffer.as_ptr() as usize || start >= end || !start.is_multiple_of(2) {
                    continue;
                }
                let name = slice::from_raw_parts(item.name, (end - start) / 2);
                let Some(length) = name.iter().position(|&character| character == 0) else {
                    continue;
                };
                out.push((String::from_utf16_lossy(&name[..length]), value));
            }
            out
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for PdhCounter {
    fn drop(&mut self) {
        use std::ffi::c_void;

        #[link(name = "pdh")]
        unsafe extern "system" {
            fn PdhCloseQuery(query: *mut c_void) -> u32;
        }
        if self.query != 0 {
            // SAFETY: This handle is owned by this value and closed exactly once.
            let _ = unsafe { PdhCloseQuery(self.query as *mut c_void) };
        }
    }
}

#[cfg(target_os = "windows")]
struct WindowsGpu(Option<PdhCounter>);

#[cfg(target_os = "windows")]
impl WindowsGpu {
    fn new() -> Self {
        Self(PdhCounter::open(r"\GPU Engine(*)\Utilization Percentage"))
    }

    fn read(&self) -> Option<f64> {
        let mut engines: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
        for (name, utilization) in self.0.as_ref()?.read_items() {
            if !(0.0..=100.0).contains(&utilization) {
                continue;
            }
            // Task Manager reports the busiest engine. PDH splits engine
            // utilization into per-process instances, so sum by engine.
            if let Some((_, engine)) = name.split_once("_luid_") {
                *engines.entry(engine.into()).or_default() += utilization;
            }
        }
        engines
            .into_values()
            .map(|usage| usage.min(100.0))
            .reduce(f64::max)
    }
}

#[allow(dead_code)]
fn parse_linux_lid_state(contents: &str) -> Option<bool> {
    let value = contents
        .split_once(':')
        .map_or(contents, |(_, rhs)| rhs)
        .trim()
        .to_ascii_lowercase();
    match value.as_str() {
        "open" => Some(true),
        "closed" => Some(false),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn power_source_status() -> (Option<f64>, Option<bool>, Option<bool>) {
    let Ok(entries) = fs::read_dir("/sys/class/power_supply") else {
        return (None, None, None);
    };
    let mut weighted_now = 0.0;
    let mut weighted_full = 0.0;
    let mut capacities = Vec::new();
    let mut ac_power: Option<bool> = None;
    let mut charging: Option<bool> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = fs::read_to_string(path.join("type")) else {
            continue;
        };
        match kind.trim() {
            "Mains" => {
                if let Ok(online) = fs::read_to_string(path.join("online")) {
                    match online.trim() {
                        "1" => ac_power = Some(true),
                        "0" => {
                            ac_power.get_or_insert(false);
                        }
                        _ => {}
                    }
                }
            }
            "Battery" => {
                if let Ok(status) = fs::read_to_string(path.join("status")) {
                    match status.trim() {
                        "Charging" => charging = Some(true),
                        "Discharging" | "Not charging" | "Full" => {
                            charging.get_or_insert(false);
                        }
                        _ => {}
                    }
                }
                let pair = ["energy_now", "energy_full"].map(|key| {
                    fs::read_to_string(path.join(key))
                        .ok()?
                        .trim()
                        .parse::<f64>()
                        .ok()
                });
                let pair = pair.into_iter().collect::<Option<Vec<_>>>();
                if let Some(values) = pair
                    && values[1] > 0.0
                {
                    weighted_now += values[0];
                    weighted_full += values[1];
                    continue;
                }
                if let Ok(value) = fs::read_to_string(path.join("capacity"))
                    && let Ok(value) = value.trim().parse::<f64>()
                    && (0.0..=100.0).contains(&value)
                {
                    capacities.push(value);
                }
            }
            _ => {}
        }
    }
    let battery = if weighted_full > 0.0 {
        percent(weighted_now, weighted_full)
    } else if capacities.is_empty() {
        None
    } else {
        Some(capacities.iter().sum::<f64>() / capacities.len() as f64)
    };
    if ac_power.is_none() && charging == Some(true) {
        ac_power = Some(true);
    }
    (battery, ac_power, charging)
}

#[cfg(target_os = "linux")]
fn lid_open() -> Option<bool> {
    let entries = fs::read_dir("/proc/acpi/button/lid").ok()?;
    for entry in entries.flatten() {
        if let Ok(contents) = fs::read_to_string(entry.path().join("state"))
            && let Some(open) = parse_linux_lid_state(&contents)
        {
            return Some(open);
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn power_source_status() -> (Option<f64>, Option<bool>, Option<bool>) {
    #[repr(C)]
    struct SystemPowerStatus {
        ac_line_status: u8,
        battery_flag: u8,
        battery_life_percent: u8,
        system_status_flag: u8,
        battery_life_time: u32,
        battery_full_life_time: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemPowerStatus(status: *mut SystemPowerStatus) -> i32;
    }
    let mut status = SystemPowerStatus {
        ac_line_status: u8::MAX,
        battery_flag: u8::MAX,
        battery_life_percent: u8::MAX,
        system_status_flag: 0,
        battery_life_time: 0,
        battery_full_life_time: 0,
    };
    // SAFETY: Windows fills the initialized structure when the pointer is valid.
    if unsafe { GetSystemPowerStatus(&mut status) } == 0 {
        return (None, None, None);
    }
    let has_battery = status.battery_flag != u8::MAX && (status.battery_flag & 128) == 0;
    let battery = (has_battery && status.battery_life_percent <= 100)
        .then(|| f64::from(status.battery_life_percent));
    let ac_power = match status.ac_line_status {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };
    let charging = has_battery.then_some((status.battery_flag & 8) != 0);
    (battery, ac_power, charging)
}

#[cfg(target_os = "windows")]
struct WindowsLidState {
    handle: *mut std::ffi::c_void,
    state: *mut std::sync::atomic::AtomicU8,
}

#[cfg(target_os = "windows")]
// SAFETY: `handle` is only unregistered on Drop and `state` points to a heap-allocated `AtomicU8`.
unsafe impl Send for WindowsLidState {}

#[cfg(target_os = "windows")]
impl WindowsLidState {
    fn new() -> Self {
        use std::sync::atomic::AtomicU8;
        use windows::{
            Win32::{
                Foundation::{HANDLE, WIN32_ERROR},
                System::Power::{
                    CallNtPowerInformation, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS,
                    POWERBROADCAST_SETTING, PowerSettingRegisterNotification,
                    SYSTEM_POWER_CAPABILITIES, SystemPowerCapabilities,
                },
                UI::WindowsAndMessaging::REGISTER_NOTIFICATION_FLAGS,
            },
            core::GUID,
        };

        const GUID_LIDSWITCH_STATE_CHANGE: GUID =
            GUID::from_u128(0xBA3E0F4D_B817_4094_A2D1_D56379E6A0F3);
        const DEVICE_NOTIFY_CALLBACK: REGISTER_NOTIFICATION_FLAGS = REGISTER_NOTIFICATION_FLAGS(2);
        const PBT_POWERSETTINGCHANGE: u32 = 0x8013;

        unsafe extern "system" fn lid_callback(
            context: *const std::ffi::c_void,
            event_type: u32,
            setting: *const std::ffi::c_void,
        ) -> u32 {
            if event_type == PBT_POWERSETTINGCHANGE && !context.is_null() && !setting.is_null() {
                // SAFETY: `context` points to our live `AtomicU8` until Drop unregisters;
                // `setting` points to a `POWERBROADCAST_SETTING` supplied by Windows.
                unsafe {
                    let atom = &*(context as *const AtomicU8);
                    let broadcast = &*(setting as *const POWERBROADCAST_SETTING);
                    if broadcast.DataLength >= 1 {
                        let open = broadcast.Data[0] != 0;
                        atom.store(
                            if open { 2 } else { 1 },
                            std::sync::atomic::Ordering::Release,
                        );
                    }
                }
            }
            0
        }

        let mut caps = SYSTEM_POWER_CAPABILITIES::default();
        // SAFETY: Output buffer matches `size_of::<SYSTEM_POWER_CAPABILITIES>()`.
        let status = unsafe {
            CallNtPowerInformation(
                SystemPowerCapabilities,
                None,
                0,
                Some((&mut caps as *mut SYSTEM_POWER_CAPABILITIES).cast()),
                std::mem::size_of::<SYSTEM_POWER_CAPABILITIES>() as u32,
            )
        };
        if status.0 != 0 || caps.LidPresent.0 == 0 {
            return Self {
                handle: std::ptr::null_mut(),
                state: std::ptr::null_mut(),
            };
        }
        let state = Box::into_raw(Box::new(AtomicU8::new(0)));
        let params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(lid_callback),
            Context: state.cast(),
        };
        let mut handle = std::ptr::null_mut();
        // SAFETY: `params` is passed by pointer as `HANDLE` when `DEVICE_NOTIFY_CALLBACK` is set.
        let reg = unsafe {
            PowerSettingRegisterNotification(
                &GUID_LIDSWITCH_STATE_CHANGE,
                DEVICE_NOTIFY_CALLBACK,
                HANDLE((&params as *const DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS) as *mut _),
                &mut handle,
            )
        };
        if reg != WIN32_ERROR(0) || handle.is_null() {
            // SAFETY: Registration failed, so no callback holds `state`.
            unsafe {
                drop(Box::from_raw(state));
            }
            return Self {
                handle: std::ptr::null_mut(),
                state: std::ptr::null_mut(),
            };
        }
        Self { handle, state }
    }

    fn read(&self) -> Option<bool> {
        if self.state.is_null() {
            return None;
        }
        // SAFETY: `self.state` remains live until `Drop`.
        match unsafe { &*self.state }.load(std::sync::atomic::Ordering::Acquire) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsLidState {
    fn drop(&mut self) {
        use windows::Win32::System::Power::{HPOWERNOTIFY, PowerSettingUnregisterNotification};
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

#[cfg(target_os = "macos")]
fn power_source_status() -> (Option<f64>, Option<bool>, Option<bool>) {
    use macos_ffi::*;

    // SAFETY: IOKit returns owned CF objects and all created CF objects are released.
    unsafe {
        let info = IOPSCopyPowerSourcesInfo();
        if info.is_null() {
            return (None, None, None);
        }
        let mut ac_power = cf_string_to_rust(IOPSGetProvidingPowerSourceType(info)).and_then(
            |source| match source.as_str() {
                "AC Power" => Some(true),
                "Battery Power" | "UPS Power" => Some(false),
                _ => None,
            },
        );
        let list = IOPSCopyPowerSourcesList(info);
        if list.is_null() {
            CFRelease(info);
            return (None, ac_power, None);
        }
        let current_key = cf_string_key(c"Current Capacity");
        let maximum_key = cf_string_key(c"Max Capacity");
        let state_key = cf_string_key(c"Power Source State");
        let charging_key = cf_string_key(c"Is Charging");
        let mut capacity = None;
        let mut charging = None;
        if !current_key.is_null()
            && !maximum_key.is_null()
            && !state_key.is_null()
            && !charging_key.is_null()
        {
            for index in 0..CFArrayGetCount(list) {
                let source = CFArrayGetValueAtIndex(list, index);
                let description = IOPSGetPowerSourceDescription(info, source);
                if description.is_null() {
                    continue;
                }
                if ac_power.is_none()
                    && let Some(state) =
                        cf_string_to_rust(CFDictionaryGetValue(description, state_key))
                {
                    ac_power = match state.as_str() {
                        "AC Power" => Some(true),
                        "Battery Power" | "UPS Power" => Some(false),
                        _ => None,
                    };
                }
                let is_charging = CFDictionaryGetValue(description, charging_key);
                if charging.is_none()
                    && !is_charging.is_null()
                    && CFGetTypeID(is_charging) == CFBooleanGetTypeID()
                {
                    charging = Some(CFBooleanGetValue(is_charging) != 0);
                }
                if capacity.is_none() {
                    let current = CFDictionaryGetValue(description, current_key);
                    let maximum = CFDictionaryGetValue(description, maximum_key);
                    let mut current_value = 0;
                    let mut maximum_value = 0;
                    if !current.is_null()
                        && !maximum.is_null()
                        && CFNumberGetValue(current, 3, (&mut current_value as *mut i32).cast())
                            != 0
                        && CFNumberGetValue(maximum, 3, (&mut maximum_value as *mut i32).cast())
                            != 0
                        && maximum_value > 0
                    {
                        capacity = percent(f64::from(current_value), f64::from(maximum_value));
                    }
                }
            }
        }
        for key in [current_key, maximum_key, state_key, charging_key] {
            if !key.is_null() {
                CFRelease(key);
            }
        }
        CFRelease(list);
        CFRelease(info);
        (capacity, ac_power, charging)
    }
}

#[cfg(target_os = "macos")]
fn lid_open() -> Option<bool> {
    use macos_ffi::*;

    // SAFETY: `IOServiceGetMatchingService` consumes `matching`; returned service and CF objects are released.
    unsafe {
        let matching = IOServiceMatching(c"IOPMrootDomain".as_ptr());
        if matching.is_null() {
            return None;
        }
        let service = IOServiceGetMatchingService(0, matching);
        if service == 0 {
            return None;
        }
        let key = cf_string_key(c"AppleClamshellState");
        let open = if key.is_null() {
            None
        } else {
            let value = IORegistryEntryCreateCFProperty(service, key, std::ptr::null(), 0);
            CFRelease(key);
            if value.is_null() {
                None
            } else {
                let result = (CFGetTypeID(value) == CFBooleanGetTypeID())
                    .then(|| CFBooleanGetValue(value) == 0);
                CFRelease(value);
                result
            }
        };
        let _ = IOObjectRelease(service);
        open
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn power_source_status() -> (Option<f64>, Option<bool>, Option<bool>) {
    (None, None, None)
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn lid_open() -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::percent;

    #[cfg(target_os = "macos")]
    #[test]
    fn apple_chip_die_filter_accepts_only_named_die_sensors() {
        use super::is_apple_pmu_die_sensor;

        assert!(is_apple_pmu_die_sensor("PMU tdie2"));
        assert!(!is_apple_pmu_die_sensor("PMU tdev2"));
        assert!(!is_apple_pmu_die_sensor("PMU tcal"));
        assert!(!is_apple_pmu_die_sensor("PMU tdie"));
    }

    #[test]
    fn percentages_are_bounded_and_reject_missing_totals() {
        assert_eq!(percent(25.0, 100.0), Some(25.0));
        assert_eq!(percent(150.0, 100.0), Some(100.0));
        assert_eq!(percent(1.0, 0.0), None);
        assert_eq!(percent(f64::NAN, 1.0), None);
    }

    #[test]
    fn converts_kelvin_and_tenths_of_kelvin_thermal_zones() {
        let c1 = super::kelvin_to_celsius(315.15).unwrap();
        assert!((c1 - 42.0).abs() < 0.01);
        let c2 = super::kelvin_to_celsius(3182.0).unwrap();
        assert!((c2 - 45.05).abs() < 0.01);
        assert_eq!(super::kelvin_to_celsius(273.15), None);
        assert_eq!(super::kelvin_to_celsius(f64::NAN), None);
    }

    #[test]
    fn classifies_hwm_cpu_gpu_and_chipset_sensors() {
        use super::{HwmSensorKind::*, classify_hwm_sensor};
        assert_eq!(
            classify_hwm_sensor("CPU Package", "/amdcpu/0", 62.5),
            Some((Cpu, true))
        );
        assert_eq!(
            classify_hwm_sensor("Core #1", "/intelcpu/0", 55.0),
            Some((Cpu, false))
        );
        assert_eq!(
            classify_hwm_sensor("GPU Core", "/gpu-nvidia/0", 68.0),
            Some((Gpu, true))
        );
        assert_eq!(
            classify_hwm_sensor("GPU Hot Spot", "/gpu-nvidia/0", 80.0),
            Some((Gpu, false))
        );
        assert_eq!(
            classify_hwm_sensor("PCH Temperature", "/lpc/nct6798d", 47.0),
            Some((Chipset, true))
        );
        assert_eq!(classify_hwm_sensor("CPU Package", "/amdcpu/0", 0.0), None);
    }

    #[test]
    fn decodes_amd_zen_and_intel_hardware_temperatures() {
        use super::{
            decode_amd_zen_temp, decode_intel_pch_temp, decode_intel_therm_status,
            decode_intel_tj_max, decode_sensor_sample, encode_sensor_sample,
        };

        // AMD Zen 2 (3700X): 480 * 0.125 = 60.0 C, no offset flag.
        let raw_60c = 480u32 << 21;
        assert_eq!(
            decode_amd_zen_temp(raw_60c, "AMD Ryzen 7 3700X 8-Core Processor"),
            Some(60.0)
        );
        // AMD Zen 2 with RANGE_SEL bit 19 (-49 C offset): 872 * 0.125 - 49 = 60.0 C.
        let raw_offset = (872u32 << 21) | 0x80000;
        assert_eq!(
            decode_amd_zen_temp(raw_offset, "AMD Ryzen 7 3700X"),
            Some(60.0)
        );
        // AMD Zen 1 1700X (-20 C Tctl offset): 640 * 0.125 - 20 = 60.0 C.
        assert_eq!(
            decode_amd_zen_temp(640u32 << 21, "AMD Ryzen 7 1700X"),
            Some(60.0)
        );
        // AMD 2700X (-10 C Tctl offset): 560 * 0.125 - 10 = 60.0 C.
        assert_eq!(
            decode_amd_zen_temp(560u32 << 21, "AMD Ryzen 7 2700X"),
            Some(60.0)
        );

        // Intel MSR: TjMax = 100 C, digital readout = 38 -> 62 C.
        let tj_max = decode_intel_tj_max(100u64 << 16);
        assert_eq!(tj_max, 100.0);
        assert_eq!(decode_intel_tj_max(0), 100.0);
        assert_eq!(
            decode_intel_therm_status((1u64 << 31) | (38u64 << 16), tj_max),
            Some(62.0)
        );
        // Bit 31 (valid) cleared -> None for core IA32_THERM_STATUS (0x19C),
        // valid for package IA32_PACKAGE_THERM_STATUS (0x1B1).
        assert_eq!(decode_intel_therm_status(38u64 << 16, tj_max), None);
        assert_eq!(
            super::decode_intel_package_therm_status(38u64 << 16, tj_max),
            Some(62.0)
        );
        assert_eq!(super::decode_intel_package_therm_status(0, tj_max), None);

        // Intel PCH legacy BAR0: 196 * 0.5 - 50 = 48.0 C.
        assert_eq!(decode_intel_pch_temp(196, 1), Some(48.0));
        assert_eq!(decode_intel_pch_temp(0x1FF, 1), None);
        // Intel PCH modern PWRM: valid bit 0x200 + 44 C.
        assert_eq!(decode_intel_pch_temp(0x200 | 44, 2), Some(44.0));
        assert_eq!(decode_intel_pch_temp(44, 2), None);

        // Sensor pipe payload roundtrip.
        let encoded = encode_sensor_sample(Some(54.25), None);
        assert_eq!(decode_sensor_sample(&encoded), (Some(54.25), None));
    }

    #[test]
    fn collects_real_drives_and_skips_virtual_mounts() {
        let gib = 1_073_741_824u64;
        let drives = super::collect_disk_metrics([
            ("C:\\", "NTFS", 500 * gib, 200 * gib),
            ("D:\\", "NTFS", 1000 * gib, 750 * gib),
            ("/", "apfs", 500 * gib, 100 * gib),
            ("/System/Volumes/Data", "apfs", 500 * gib, 100 * gib),
            ("/Volumes/Backup", "exfat", 2000 * gib, 1500 * gib),
            ("/snap/core22/1", "squashfs", 100 * gib, 0),
            ("/run/user/1000", "tmpfs", 4 * gib, 4 * gib),
            ("E:\\", "NTFS", 0, 0),
        ]);
        assert_eq!(drives.len(), 4);
        assert_eq!(drives["C:"].usage_percent, 60.0);
        assert_eq!(drives["C:"].used_gb, 300.0);
        assert_eq!(drives["C:"].free_gb, 200.0);
        assert_eq!(drives["C:"].total_gb, 500.0);
        assert_eq!(drives["D:"].usage_percent, 25.0);
        assert_eq!(drives["/"].usage_percent, 80.0);
        assert_eq!(drives["/Volumes/Backup"].usage_percent, 25.0);
    }

    #[test]
    fn parses_linux_acpi_lid_state() {
        assert_eq!(
            super::parse_linux_lid_state("state:      open\n"),
            Some(true)
        );
        assert_eq!(
            super::parse_linux_lid_state("state:      closed\n"),
            Some(false)
        );
        assert_eq!(super::parse_linux_lid_state("unknown"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_power_source_and_lid_queries_succeed() {
        let (_battery, ac_power, _charging) = super::power_source_status();
        assert!(ac_power.is_some());
        let _ = super::lid_open();
    }
}
