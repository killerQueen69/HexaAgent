//! Active network interface type, Wi-Fi SSID, and local IP sensors.
use super::{Message, RETAINED, apply_category, mqtt_device, mqtt_origin};
use crate::mqtt_config::{Config, Entity};
use anyhow::Result;
use rumqttc::Client;
use serde_json::json;
use std::{
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::mpsc,
    time::{Duration, Instant},
};

const POLL_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NetworkSnapshot {
    pub(crate) interface_type: &'static str,
    pub(crate) interface: Option<String>,
    pub(crate) ssid: Option<String>,
    pub(crate) local_ip: Option<String>,
}

impl Default for NetworkSnapshot {
    fn default() -> Self {
        Self {
            interface_type: "disconnected",
            interface: None,
            ssid: None,
            local_ip: None,
        }
    }
}

pub(super) struct NetworkSensor {
    state_topic: String,
    worker: Option<mpsc::SyncSender<()>>,
    poll_at: Option<Instant>,
    snapshot: Option<NetworkSnapshot>,
    last_published: Option<NetworkSnapshot>,
}

impl NetworkSensor {
    pub(super) fn new(base: &str) -> Self {
        Self {
            state_topic: format!("{base}/network/state"),
            worker: None,
            poll_at: None,
            snapshot: None,
            last_published: None,
        }
    }

    pub(super) fn deadline(&self, active: bool) -> Option<Instant> {
        active.then_some(self.poll_at).flatten()
    }

    pub(super) fn poll_when(&mut self, enabled: bool, now: Instant, tx: &mpsc::Sender<Message>) {
        if !enabled {
            self.poll_at = None;
            return;
        }
        if self.poll_at.is_some_and(|at| at > now) {
            return;
        }
        let worker = self.worker.get_or_insert_with(|| {
            let (trigger, rx) = mpsc::sync_channel(1);
            let tx = tx.clone();
            std::thread::Builder::new()
                .name("network-info".into())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        if tx.send(Message::NetworkInfo(read_snapshot())).is_err() {
                            break;
                        }
                    }
                })
                .ok();
            trigger
        });
        let _ = worker.try_send(());
        self.poll_at = Some(now + POLL_INTERVAL);
    }

    pub(super) fn receive(&mut self, snapshot: NetworkSnapshot) {
        self.snapshot = Some(snapshot);
    }

    pub(super) fn stop(&mut self) {
        self.worker = None;
        self.poll_at = None;
        self.snapshot = None;
    }

    pub(super) fn discover(
        &mut self,
        client: &Client,
        cfg: &Config,
        available: &str,
    ) -> Result<()> {
        let node = &cfg.node;
        let device = mqtt_device(cfg);
        let origin = mqtt_origin();
        let enabled = cfg.exposes(Entity::Network);
        let entities = [
            (
                "network_type",
                "Network interface",
                "mdi:network",
                "{{ value_json.interface_type }}",
                true,
            ),
            (
                "wifi_ssid",
                "Wi-Fi SSID",
                "mdi:wifi",
                "{{ value_json.ssid | default(none) }}",
                false,
            ),
            (
                "local_ip",
                "Local IP",
                "mdi:ip-network",
                "{{ value_json.local_ip | default(none) }}",
                false,
            ),
        ];
        for (key, name, icon, template, with_attrs) in entities {
            let payload = if enabled {
                let mut config = json!({
                    "device": device,
                    "origin": origin,
                    "name": name,
                    "icon": icon,
                    "unique_id": format!("hexa_agent_{node}_{key}"),
                    "default_entity_id": format!("sensor.{node}_{key}"),
                    "state_topic": self.state_topic,
                    "value_template": template,
                    "availability_topic": available,
                    "qos": 1,
                });
                apply_category(&mut config, Entity::Network.ha_category());
                if with_attrs {
                    config["json_attributes_topic"] = json!(self.state_topic);
                    config["json_attributes_template"] = json!(
                        "{{ {'interface': value_json.interface, 'ssid': value_json.ssid, 'local_ip': value_json.local_ip} | to_json }}"
                    );
                }
                config.to_string()
            } else {
                String::new()
            };
            client.try_publish(
                format!("homeassistant/sensor/hexa_agent_{node}_{key}/config"),
                payload,
                RETAINED,
            )?;
        }
        self.last_published = None;
        if !enabled {
            client.try_publish(&self.state_topic, "", RETAINED)?;
        }
        Ok(())
    }

    pub(super) fn publish(&mut self, client: &Client, cfg: &Config) -> Result<()> {
        if !cfg.exposes(Entity::Network) {
            return Ok(());
        }
        let Some(snapshot) = self.snapshot.as_ref() else {
            return Ok(());
        };
        if self.last_published.as_ref() == Some(snapshot) {
            return Ok(());
        }
        let payload = json!({
            "interface_type": snapshot.interface_type,
            "interface": snapshot.interface,
            "ssid": snapshot.ssid,
            "local_ip": snapshot.local_ip,
        });
        client.try_publish(&self.state_topic, payload.to_string(), RETAINED)?;
        self.last_published = Some(snapshot.clone());
        Ok(())
    }
}

fn outbound_local_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    for target in ["1.1.1.1:80", "192.0.2.1:80"] {
        if socket.connect(target).is_ok()
            && let Ok(SocketAddr::V4(addr)) = socket.local_addr()
        {
            let ip = *addr.ip();
            if !ip.is_loopback() && !ip.is_unspecified() {
                return Some(ip);
            }
        }
    }
    None
}

#[allow(dead_code)]
fn sanitize_ssid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("<redacted>")
        || trimmed.eq_ignore_ascii_case("redacted")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return None;
    }
    Some(trimmed.to_owned())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn bounded_stdout(program: &str, args: &[&str]) -> Option<String> {
    use std::process::{Command, Stdio};

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let output = child.wait_with_output().ok()?;
                return String::from_utf8(output.stdout).ok();
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[allow(dead_code)]
fn parse_macos_default_interface(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        line.trim()
            .strip_prefix("interface:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    })
}

#[allow(dead_code)]
fn classify_macos_port(listing: &str, iface: &str) -> &'static str {
    let mut current_port = String::new();
    for line in listing.lines() {
        if let Some(port) = line.strip_prefix("Hardware Port:") {
            current_port = port.trim().to_ascii_lowercase();
        } else if let Some(dev) = line.strip_prefix("Device:")
            && dev.trim() == iface
        {
            if current_port.contains("wi-fi") || current_port.contains("wifi") {
                return "wifi";
            }
            if ["ethernet", "thunderbolt", "usb", "lan"]
                .iter()
                .any(|k| current_port.contains(k))
            {
                return "ethernet";
            }
            return "other";
        }
    }
    "other"
}

#[allow(dead_code)]
fn find_macos_wifi_device(listing: &str) -> Option<String> {
    let mut is_wifi = false;
    for line in listing.lines() {
        if let Some(port) = line.strip_prefix("Hardware Port:") {
            let port = port.trim().to_ascii_lowercase();
            is_wifi = port.contains("wi-fi") || port.contains("wifi");
        } else if let Some(dev) = line.strip_prefix("Device:")
            && is_wifi
        {
            let dev = dev.trim();
            if !dev.is_empty() {
                return Some(dev.to_owned());
            }
        }
    }
    None
}

#[allow(dead_code)]
fn parse_macos_ssid(
    ipconfig_summary: Option<&str>,
    airport_output: Option<&str>,
) -> Option<String> {
    if let Some(summary) = ipconfig_summary {
        for line in summary.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("SSID :")
                && let Some(ssid) = sanitize_ssid(rest)
            {
                return Some(ssid);
            }
        }
    }
    if let Some(airport) = airport_output {
        for line in airport.lines() {
            if let Some(rest) = line.trim().strip_prefix("Current Wi-Fi Network:")
                && let Some(ssid) = sanitize_ssid(rest)
            {
                return Some(ssid);
            }
        }
    }
    None
}

#[allow(dead_code)]
fn parse_linux_default_interface(proc_net_route: &str) -> Option<String> {
    for line in proc_net_route.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let iface = fields.next()?;
        let destination = fields.next()?;
        let _gateway = fields.next()?;
        let flags = fields.next()?;
        let flags = u32::from_str_radix(flags, 16).ok().unwrap_or(0);
        // RTF_UP = 0x1, default route has destination 00000000.
        if destination == "00000000" && (flags & 0x1) != 0 {
            return Some(iface.to_owned());
        }
    }
    None
}

#[allow(dead_code)]
fn parse_nmcli_active_ssid(output: &str) -> Option<String> {
    for line in output.lines() {
        if let Some(ssid) = line.strip_prefix("yes:")
            && let Some(ssid) = sanitize_ssid(ssid)
        {
            return Some(ssid);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn macos_corewlan_ssid(iface: &str) -> Option<String> {
    use objc2::{
        msg_send,
        rc::{Retained, autoreleasepool},
        runtime::{AnyClass, AnyObject},
    };
    use objc2_foundation::NSString;

    #[link(name = "CoreWLAN", kind = "framework")]
    unsafe extern "C" {}

    autoreleasepool(|_| {
        let cls = AnyClass::get(c"CWWiFiClient")?;
        // SAFETY: `sharedWiFiClient` returns the shared `CWWiFiClient` singleton or nil.
        let client: Option<Retained<AnyObject>> = unsafe { msg_send![cls, sharedWiFiClient] };
        let client = client?;
        let name = NSString::from_str(iface);
        // SAFETY: `interfaceWithName:` takes an `NSString` and returns a `CWInterface` or nil.
        let wifi: Option<Retained<AnyObject>> =
            unsafe { msg_send![&*client, interfaceWithName: &*name] };
        let wifi = wifi.or_else(|| {
            // SAFETY: `interface` returns the default `CWInterface` or nil.
            unsafe { msg_send![&*client, interface] }
        })?;
        // SAFETY: `ssid` returns an `NSString` or nil when not associated or redacted.
        let ssid: Option<Retained<NSString>> = unsafe { msg_send![&*wifi, ssid] };
        ssid.and_then(|s| sanitize_ssid(&s.to_string()))
    })
}

#[cfg(target_os = "macos")]
pub(crate) fn request_macos_location_if_needed() {
    use objc2::{
        msg_send,
        rc::{Retained, autoreleasepool},
        runtime::{AnyClass, AnyObject},
    };
    use objc2_foundation::NSBundle;
    use std::cell::RefCell;

    #[link(name = "CoreLocation", kind = "framework")]
    unsafe extern "C" {}

    thread_local! {
        static LOCATION_MANAGER: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
    }

    autoreleasepool(|_| {
        if NSBundle::mainBundle().bundleIdentifier().is_none() {
            return;
        }
        let Some(cls) = AnyClass::get(c"CLLocationManager") else {
            return;
        };
        LOCATION_MANAGER.with(|slot| {
            let mut slot = slot.borrow_mut();
            let manager = slot.get_or_insert_with(|| {
                // SAFETY: `CLLocationManager` is created on the main UI thread.
                unsafe { msg_send![cls, new] }
            });
            // SAFETY: `authorizationStatus` returns `CLAuthorizationStatus` (0 = NotDetermined).
            let status: i32 = unsafe { msg_send![&**manager, authorizationStatus] };
            if status == 0 {
                // SAFETY: Triggers the standard macOS Location Services prompt for Wi-Fi SSID access.
                let _: () = unsafe { msg_send![&**manager, requestWhenInUseAuthorization] };
            }
        });
    });
}

#[cfg(target_os = "macos")]
pub(crate) fn read_snapshot() -> NetworkSnapshot {
    let local_ip = outbound_local_ipv4();
    let iface = bounded_stdout("/sbin/route", &["-n", "get", "default"])
        .as_deref()
        .and_then(parse_macos_default_interface);
    let Some(iface) = iface else {
        return NetworkSnapshot {
            interface_type: if local_ip.is_some() {
                "other"
            } else {
                "disconnected"
            },
            interface: None,
            ssid: None,
            local_ip: local_ip.map(|ip| ip.to_string()),
        };
    };
    let ports =
        bounded_stdout("/usr/sbin/networksetup", &["-listallhardwareports"]).unwrap_or_default();
    let interface_type = classify_macos_port(&ports, &iface);
    let local_ip = local_ip.map(|ip| ip.to_string()).or_else(|| {
        bounded_stdout("/usr/sbin/ipconfig", &["getifaddr", &iface])
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    });
    let wifi_iface = if interface_type == "wifi" {
        Some(iface.clone())
    } else {
        find_macos_wifi_device(&ports)
    };
    let ssid = wifi_iface.as_deref().and_then(|dev| {
        macos_corewlan_ssid(dev).or_else(|| {
            let summary = bounded_stdout("/usr/sbin/ipconfig", &["getsummary", dev]);
            let airport = bounded_stdout("/usr/sbin/networksetup", &["-getairportnetwork", dev]);
            parse_macos_ssid(summary.as_deref(), airport.as_deref())
        })
    });
    NetworkSnapshot {
        interface_type,
        interface: Some(iface),
        ssid,
        local_ip,
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn read_snapshot() -> NetworkSnapshot {
    let local_ip = outbound_local_ipv4().map(|ip| ip.to_string());
    let iface = std::fs::read_to_string("/proc/net/route")
        .ok()
        .as_deref()
        .and_then(parse_linux_default_interface);
    let Some(iface) = iface else {
        return NetworkSnapshot {
            interface_type: if local_ip.is_some() {
                "other"
            } else {
                "disconnected"
            },
            interface: None,
            ssid: None,
            local_ip,
        };
    };
    let sys_path = std::path::Path::new("/sys/class/net").join(&iface);
    let interface_type = if sys_path.join("wireless").exists() || sys_path.join("phy80211").exists()
    {
        "wifi"
    } else if std::fs::read_to_string(sys_path.join("type"))
        .map(|kind| kind.trim() == "1")
        .unwrap_or(false)
    {
        "ethernet"
    } else {
        "other"
    };
    let has_wifi = interface_type == "wifi"
        || std::fs::read_dir("/sys/class/net")
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| {
                let p = entry.path();
                p.join("wireless").exists() || p.join("phy80211").exists()
            });
    let ssid = if has_wifi {
        let iwgetid_args: &[&str] = if interface_type == "wifi" {
            &["-r", &iface]
        } else {
            &["-r"]
        };
        bounded_stdout("iwgetid", iwgetid_args)
            .as_deref()
            .and_then(sanitize_ssid)
            .or_else(|| {
                bounded_stdout("nmcli", &["-t", "-f", "active,ssid", "dev", "wifi"])
                    .as_deref()
                    .and_then(parse_nmcli_active_ssid)
            })
    } else {
        None
    }
    .or_else(|| {
        bounded_stdout("nmcli", &["-t", "-f", "active,name", "con", "show"])
            .as_deref()
            .and_then(parse_nmcli_active_ssid)
    });
    NetworkSnapshot {
        interface_type,
        interface: Some(iface),
        ssid,
        local_ip,
    }
}

#[allow(dead_code)]
fn parse_guid_parts(raw: &str) -> Option<(u32, u16, u16, [u8; 8])> {
    let trimmed = raw
        .trim()
        .strip_prefix('{')
        .unwrap_or(raw.trim())
        .strip_suffix('}')
        .unwrap_or(raw.trim());
    let mut parts = trimmed.split('-');
    let d1 = u32::from_str_radix(parts.next()?, 16).ok()?;
    let d2 = u16::from_str_radix(parts.next()?, 16).ok()?;
    let d3 = u16::from_str_radix(parts.next()?, 16).ok()?;
    let p4 = parts.next()?;
    let p5 = parts.next()?;
    if parts.next().is_some() || p4.len() != 4 || p5.len() != 12 {
        return None;
    }
    let mut d4 = [0u8; 8];
    d4[0] = u8::from_str_radix(&p4[0..2], 16).ok()?;
    d4[1] = u8::from_str_radix(&p4[2..4], 16).ok()?;
    for (i, slot) in d4[2..].iter_mut().enumerate() {
        *slot = u8::from_str_radix(&p5[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some((d1, d2, d3, d4))
}

#[cfg(windows)]
pub(crate) fn read_snapshot() -> NetworkSnapshot {
    use windows::{
        Win32::{
            Foundation::ERROR_BUFFER_OVERFLOW,
            NetworkManagement::{
                IpHelper::{
                    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
                    GET_ADAPTERS_ADDRESSES_FLAGS, GetAdaptersAddresses, IF_TYPE_ETHERNET_CSMACD,
                    IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH,
                },
                Ndis::IfOperStatusUp,
            },
            Networking::WinSock::{AF_INET, SOCKADDR_IN},
        },
        core::{GUID, PSTR, PWSTR},
    };

    fn pwstr_to_string(value: PWSTR) -> String {
        if value.is_null() {
            return String::new();
        }
        // SAFETY: `value` is a non-null NUL-terminated UTF-16 string in the adapter buffer.
        unsafe { value.to_string() }.unwrap_or_default()
    }

    fn pstr_to_guid(value: PSTR) -> Option<GUID> {
        if value.is_null() {
            return None;
        }
        // SAFETY: `value` is a non-null NUL-terminated ASCII adapter GUID string in the adapter buffer.
        let text = unsafe { value.to_string() }.ok()?;
        let (data1, data2, data3, data4) = parse_guid_parts(&text)?;
        Some(GUID::from_values(data1, data2, data3, data4))
    }

    let target_ip = outbound_local_ipv4();
    let flags = GET_ADAPTERS_ADDRESSES_FLAGS(
        GAA_FLAG_SKIP_ANYCAST.0 | GAA_FLAG_SKIP_MULTICAST.0 | GAA_FLAG_SKIP_DNS_SERVER.0,
    );
    let mut size = 16 * 1024u32;
    let mut buffer = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
    let mut chosen: Option<(&'static str, String, Option<Ipv4Addr>, Option<GUID>)> = None;
    let mut wifi_guids: Vec<GUID> = Vec::new();

    for _ in 0..3 {
        // SAFETY: `buffer` is `usize`-aligned and has at least `size` writable bytes.
        let status = unsafe {
            GetAdaptersAddresses(
                AF_INET.0.into(),
                flags,
                None,
                Some(buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()),
                &mut size,
            )
        };
        if status == 0 {
            let mut ptr = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            while !ptr.is_null() {
                // SAFETY: `ptr` walks the linked list written into `buffer` by Windows.
                let adapter = unsafe { &*ptr };
                if adapter.OperStatus == IfOperStatusUp {
                    let kind = if adapter.IfType == IF_TYPE_ETHERNET_CSMACD {
                        Some("ethernet")
                    } else if adapter.IfType == IF_TYPE_IEEE80211 {
                        if let Some(guid) = pstr_to_guid(adapter.AdapterName)
                            && !wifi_guids.contains(&guid)
                        {
                            wifi_guids.push(guid);
                        }
                        Some("wifi")
                    } else {
                        None
                    };
                    if let Some(kind) = kind {
                        let friendly = pwstr_to_string(adapter.FriendlyName);
                        let adapter_guid = pstr_to_guid(adapter.AdapterName);
                        let mut ip = None;
                        let mut unicast = adapter.FirstUnicastAddress;
                        while !unicast.is_null() {
                            // SAFETY: `unicast` walks the unicast address list inside `buffer`.
                            let entry = unsafe { &*unicast };
                            if !entry.Address.lpSockaddr.is_null()
                                && entry.Address.iSockaddrLength
                                    >= std::mem::size_of::<SOCKADDR_IN>() as i32
                            {
                                // SAFETY: `AF_INET` requested and length verified >= `SOCKADDR_IN`.
                                let sockaddr =
                                    unsafe { &*(entry.Address.lpSockaddr as *const SOCKADDR_IN) };
                                if sockaddr.sin_family == AF_INET {
                                    // SAFETY: `S_un.S_addr` is a 4-byte IPv4 address in network order.
                                    let raw = unsafe { sockaddr.sin_addr.S_un.S_addr };
                                    let candidate = Ipv4Addr::from(u32::from_be(raw));
                                    if !candidate.is_loopback() && !candidate.is_unspecified() {
                                        ip = Some(candidate);
                                        if target_ip == Some(candidate) {
                                            break;
                                        }
                                    }
                                }
                            }
                            unicast = entry.Next;
                        }
                        let matches_target = target_ip.is_some() && ip == target_ip;
                        let upgrade_to_ethernet = chosen
                            .as_ref()
                            .is_some_and(|c| c.0 != "ethernet" && c.2 != target_ip)
                            && kind == "ethernet"
                            && ip.is_some();
                        if matches_target || chosen.is_none() || upgrade_to_ethernet {
                            chosen = Some((kind, friendly, ip, adapter_guid));
                        }
                    }
                }
                ptr = adapter.Next;
            }
            break;
        }
        if status != ERROR_BUFFER_OVERFLOW.0 || size == 0 || size > 4 * 1024 * 1024 {
            break;
        }
        buffer.resize((size as usize).div_ceil(std::mem::size_of::<usize>()), 0);
    }

    let chosen_guid = chosen.as_ref().and_then(|c| c.3);
    let ssid = windows_wifi_ssid(&mut wifi_guids)
        .or_else(|| windows_nlm_network_name(chosen_guid, &wifi_guids));
    match chosen {
        Some((interface_type, interface, ip, _)) => NetworkSnapshot {
            interface_type,
            interface: (!interface.is_empty()).then_some(interface),
            ssid,
            local_ip: ip.or(target_ip).map(|addr| addr.to_string()),
        },
        None => NetworkSnapshot {
            interface_type: if target_ip.is_some() {
                "other"
            } else {
                "disconnected"
            },
            interface: None,
            ssid,
            local_ip: target_ip.map(|addr| addr.to_string()),
        },
    }
}

#[cfg(windows)]
fn windows_wifi_ssid(wifi_guids: &mut Vec<windows::core::GUID>) -> Option<String> {
    use std::ffi::c_void;
    use windows::{
        Win32::{
            Foundation::FreeLibrary,
            System::LibraryLoader::{GetProcAddress, LoadLibraryW},
        },
        core::{GUID, s, w},
    };

    #[repr(C)]
    struct WlanInterfaceInfo {
        guid: GUID,
        description: [u16; 256],
        state: u32,
    }
    #[repr(C)]
    struct WlanInterfaceInfoList {
        number_of_items: u32,
        index: u32,
        info: [WlanInterfaceInfo; 1],
    }
    #[repr(C)]
    struct Dot11Ssid {
        length: u32,
        ssid: [u8; 32],
    }
    #[repr(C)]
    struct WlanAssociationAttributes {
        dot11_ssid: Dot11Ssid,
    }
    #[repr(C)]
    struct WlanConnectionAttributes {
        state: u32,
        connection_mode: u32,
        profile_name: [u16; 256],
        association: WlanAssociationAttributes,
    }

    type WlanOpenHandleFn =
        unsafe extern "system" fn(u32, *mut c_void, *mut u32, *mut *mut c_void) -> u32;
    type WlanCloseHandleFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
    type WlanEnumInterfacesFn =
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut WlanInterfaceInfoList) -> u32;
    type WlanQueryInterfaceFn = unsafe extern "system" fn(
        *mut c_void,
        *const GUID,
        u32,
        *mut c_void,
        *mut u32,
        *mut *mut c_void,
        *mut u32,
    ) -> u32;
    type WlanFreeMemoryFn = unsafe extern "system" fn(*mut c_void);

    const WLAN_INTERFACE_STATE_CONNECTED: u32 = 1;
    const WLAN_INTF_OPCODE_CURRENT_CONNECTION: u32 = 7;

    // SAFETY: `wlanapi.dll` is a standard Windows system DLL; all handles and buffers are released.
    unsafe {
        let module = LoadLibraryW(w!("wlanapi.dll")).ok()?;
        let result = (|| -> Option<String> {
            let open: WlanOpenHandleFn =
                std::mem::transmute(GetProcAddress(module, s!("WlanOpenHandle"))?);
            let close: WlanCloseHandleFn =
                std::mem::transmute(GetProcAddress(module, s!("WlanCloseHandle"))?);
            let enum_ifaces: WlanEnumInterfacesFn =
                std::mem::transmute(GetProcAddress(module, s!("WlanEnumInterfaces"))?);
            let query: WlanQueryInterfaceFn =
                std::mem::transmute(GetProcAddress(module, s!("WlanQueryInterface"))?);
            let free_mem: WlanFreeMemoryFn =
                std::mem::transmute(GetProcAddress(module, s!("WlanFreeMemory"))?);

            let mut negotiated = 0u32;
            let mut handle = std::ptr::null_mut();
            if open(2, std::ptr::null_mut(), &mut negotiated, &mut handle) != 0 || handle.is_null()
            {
                return None;
            }
            let mut list: *mut WlanInterfaceInfoList = std::ptr::null_mut();
            let mut ssid = None;
            if enum_ifaces(handle, std::ptr::null_mut(), &mut list) == 0 && !list.is_null() {
                let count = (*list).number_of_items as usize;
                let items = std::slice::from_raw_parts((*list).info.as_ptr(), count);
                for item in items {
                    if item.state != WLAN_INTERFACE_STATE_CONNECTED {
                        continue;
                    }
                    if !wifi_guids.contains(&item.guid) {
                        wifi_guids.push(item.guid);
                    }
                    let mut data_size = 0u32;
                    let mut data = std::ptr::null_mut();
                    let mut value_type = 0u32;
                    if query(
                        handle,
                        &item.guid,
                        WLAN_INTF_OPCODE_CURRENT_CONNECTION,
                        std::ptr::null_mut(),
                        &mut data_size,
                        &mut data,
                        &mut value_type,
                    ) == 0
                        && !data.is_null()
                    {
                        if data_size as usize >= std::mem::size_of::<WlanConnectionAttributes>() {
                            let attrs = &*(data as *const WlanConnectionAttributes);
                            let len = (attrs.association.dot11_ssid.length as usize).min(32);
                            let text =
                                String::from_utf8_lossy(&attrs.association.dot11_ssid.ssid[..len]);
                            ssid = sanitize_ssid(&text).or_else(|| {
                                let end = attrs
                                    .profile_name
                                    .iter()
                                    .position(|&c| c == 0)
                                    .unwrap_or(attrs.profile_name.len());
                                sanitize_ssid(&String::from_utf16_lossy(&attrs.profile_name[..end]))
                            });
                        }
                        free_mem(data);
                        if ssid.is_some() {
                            break;
                        }
                    }
                }
                free_mem(list.cast());
            }
            let _ = close(handle, std::ptr::null_mut());
            ssid
        })();
        let _ = FreeLibrary(module);
        result
    }
}

/// Fallback via Windows Network List Manager: returns the connected Wi-Fi profile name
/// (even on Windows 11 24H2+ when Location Services blocks `WlanQueryInterface`) or the
/// active Ethernet network name when Wi-Fi is disconnected.
#[cfg(windows)]
fn windows_nlm_network_name(
    chosen_guid: Option<windows::core::GUID>,
    wifi_guids: &[windows::core::GUID],
) -> Option<String> {
    use crate::windows_com::ComGuard;
    use windows::Win32::{
        Networking::NetworkListManager::{INetworkListManager, NetworkListManager},
        System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance},
    };

    let _com = ComGuard::init_best_effort(COINIT_MULTITHREADED);
    // SAFETY: COM is initialized on this thread; `NetworkListManager` is a standard Windows COM class.
    let manager: INetworkListManager =
        unsafe { CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL) }.ok()?;
    // SAFETY: `manager` is a valid `INetworkListManager` interface.
    let conns = unsafe { manager.GetNetworkConnections() }.ok()?;
    let mut best: Option<(u8, String)> = None;
    loop {
        let mut slot = [None];
        let mut fetched = 0u32;
        // SAFETY: `conns` is a valid `IEnumNetworkConnections` enumerator.
        if unsafe { conns.Next(&mut slot, Some(&mut fetched)) }.is_err() || fetched == 0 {
            break;
        }
        let Some(conn) = slot[0].take() else {
            break;
        };
        // SAFETY: `conn` is a valid `INetworkConnection` interface.
        let adapter_id = unsafe { conn.GetAdapterId() }.ok();
        // SAFETY: `conn` is a valid `INetworkConnection` interface.
        let connected = unsafe { conn.IsConnected() }.is_ok_and(|b| b.as_bool());
        // SAFETY: `conn` is a valid `INetworkConnection` interface.
        let internet = unsafe { conn.IsConnectedToInternet() }.is_ok_and(|b| b.as_bool());
        let rank = if adapter_id.is_some_and(|id| wifi_guids.contains(&id)) && connected {
            0
        } else if chosen_guid.is_some() && adapter_id == chosen_guid && connected {
            1
        } else if internet {
            2
        } else if connected {
            3
        } else {
            continue;
        };
        if best.as_ref().is_some_and(|(r, _)| *r <= rank) {
            continue;
        }
        // SAFETY: `conn` is a valid `INetworkConnection`; `GetNetwork` returns a COM-owned `INetwork`.
        let Ok(network) = (unsafe { conn.GetNetwork() }) else {
            continue;
        };
        // SAFETY: `network` is a valid `INetwork`; `GetName` returns a COM-owned `BSTR`.
        if let Ok(name) = unsafe { network.GetName() }
            && let Some(ssid) = sanitize_ssid(&name.to_string())
        {
            best = Some((rank, ssid));
            if rank == 0 {
                break;
            }
        }
    }
    best.map(|(_, name)| name)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(crate) fn read_snapshot() -> NetworkSnapshot {
    let local_ip = outbound_local_ipv4().map(|ip| ip.to_string());
    NetworkSnapshot {
        interface_type: if local_ip.is_some() {
            "other"
        } else {
            "disconnected"
        },
        interface: None,
        ssid: None,
        local_ip,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_route_ports_and_ssid_filtering_redacted() {
        let route = "   route to: default\n  interface: en0\n";
        assert_eq!(parse_macos_default_interface(route).as_deref(), Some("en0"));
        let ports = "\
Hardware Port: Ethernet Adapter (en4)
Device: en4
Ethernet Address: b6:21:92:6a:a7:44

Hardware Port: Wi-Fi
Device: en0
Ethernet Address: 60:3e:5f:7f:1f:83
";
        assert_eq!(classify_macos_port(ports, "en0"), "wifi");
        assert_eq!(classify_macos_port(ports, "en4"), "ethernet");
        assert_eq!(classify_macos_port(ports, "utun0"), "other");
        assert_eq!(find_macos_wifi_device(ports).as_deref(), Some("en0"));
        assert_eq!(parse_macos_ssid(Some("  SSID : <redacted>\n"), None), None);
        assert_eq!(
            parse_macos_ssid(Some("  SSID : Office5G\n"), None).as_deref(),
            Some("Office5G")
        );
        assert_eq!(
            parse_macos_ssid(
                Some("  SSID : <redacted>\n"),
                Some("Current Wi-Fi Network: HomeWiFi\n")
            )
            .as_deref(),
            Some("HomeWiFi")
        );
    }

    #[test]
    fn parses_linux_route_and_nmcli_ssid() {
        let route = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask
wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000
wlan0\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF
";
        assert_eq!(
            parse_linux_default_interface(route).as_deref(),
            Some("wlan0")
        );
        assert_eq!(
            parse_nmcli_active_ssid("no:Guest\nyes:MyHomeNet\n").as_deref(),
            Some("MyHomeNet")
        );
    }

    #[test]
    fn parses_windows_adapter_guids() {
        assert_eq!(
            parse_guid_parts("{12345678-9ABC-DEF0-1234-56789ABCDEF0}"),
            Some((
                0x1234_5678,
                0x9ABC,
                0xDEF0,
                [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0]
            ))
        );
        assert_eq!(parse_guid_parts("not-a-guid"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_network_snapshot_runs_cleanly() {
        let snapshot = read_snapshot();
        assert!(matches!(
            snapshot.interface_type,
            "wifi" | "ethernet" | "other" | "disconnected"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn windows_network_snapshot_runs_cleanly() {
        let snapshot = read_snapshot();
        assert!(matches!(
            snapshot.interface_type,
            "wifi" | "ethernet" | "other" | "disconnected"
        ));
    }
}
