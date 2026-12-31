#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

pub(super) fn detected_macs() -> Vec<String> {
    platform::detected_macs()
}

pub(super) fn detected_mac_list() -> Option<String> {
    let macs = detected_macs();
    (!macs.is_empty()).then(|| macs.join(", "))
}

fn canonical_mac(value: &str) -> Option<String> {
    let mut parts = value.trim().split([':', '-']);
    let mut octets = [0u8; 6];
    for octet in &mut octets {
        let part = parts.next()?;
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *octet = u8::from_str_radix(part, 16).ok()?;
    }
    if parts.next().is_some()
        || octets == [0; 6]
        || octets == [0x02, 0, 0, 0, 0, 0]
        || octets[0] & 1 != 0
    {
        return None;
    }
    Some(
        octets
            .iter()
            .map(|octet| format!("{octet:02x}"))
            .collect::<Vec<_>>()
            .join(":"),
    )
}

fn dedup_sorted_macs(mut candidates: Vec<((bool, bool), String)>) -> Vec<String> {
    if candidates.iter().any(|((not_active, _), _)| !*not_active) {
        candidates.retain(|((not_active, _), _)| !*not_active);
    }
    if candidates.iter().any(|((_, not_wired), _)| !*not_wired) {
        candidates.retain(|((_, not_wired), _)| !*not_wired);
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut result = Vec::new();
    for (_, mac) in candidates {
        if !result.contains(&mac) {
            result.push(mac);
        }
    }
    result
}

#[allow(dead_code)]
fn is_virtual_windows_adapter(name: &str, description: &str) -> bool {
    let combined = format!(
        "{} {}",
        name.to_ascii_lowercase(),
        description.to_ascii_lowercase()
    );
    [
        "virtual",
        "vmware",
        "virtualbox",
        "hyper-v",
        "vethernet",
        "tailscale",
        "wireguard",
        "zerotier",
        "nordlynx",
        "wintun",
        "tap-windows",
        "bluetooth",
        "loopback",
        "npcap",
        "wsl",
        "wan miniport",
        "teredo",
        "isatap",
        "6to4",
    ]
    .iter()
    .any(|needle| combined.contains(needle))
}

#[cfg(target_os = "macos")]
fn bounded_command(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    use std::process::{Command, Stdio};

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok().map(|output| output.stdout),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{canonical_mac, dedup_sorted_macs};
    use std::fs;

    pub(super) fn detected_macs() -> Vec<String> {
        let Ok(entries) = fs::read_dir("/sys/class/net") else {
            return Vec::new();
        };
        let candidates = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == "lo"
                    || ["docker", "veth", "virbr", "br-", "tun", "tap", "wg"]
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
                {
                    return None;
                }
                let path = entry.path();
                if !path.join("device").exists() {
                    return None;
                }
                let address = fs::read_to_string(path.join("address")).ok()?;
                let mac = canonical_mac(&address)?;
                let wired = !path.join("wireless").exists();
                let active = fs::read_to_string(path.join("operstate"))
                    .map(|state| state.trim() == "up")
                    .unwrap_or(false);
                Some(((!active, !wired), mac))
            })
            .collect();
        dedup_sorted_macs(candidates)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{bounded_command, canonical_mac, dedup_sorted_macs};

    pub(super) fn detected_macs() -> Vec<String> {
        let Some(listing) = bounded_command("/usr/sbin/networksetup", &["-listallhardwareports"])
        else {
            return Vec::new();
        };
        let listing = String::from_utf8_lossy(&listing);
        let mut candidates = Vec::new();
        let mut port = String::new();
        let mut device = String::new();
        let mut permanent_mac = None;
        for line in listing.lines().chain(std::iter::once("")) {
            if let Some(label) = line.strip_prefix("Hardware Port:") {
                port = label.trim().to_ascii_lowercase();
            } else if let Some(name) = line.strip_prefix("Device:") {
                device = name.trim().to_owned();
            } else if let Some(mac) = line.strip_prefix("Ethernet Address:") {
                permanent_mac = canonical_mac(mac);
            } else if line.is_empty() && !device.is_empty() {
                let wired = ["ethernet", "thunderbolt", "usb"]
                    .iter()
                    .any(|kind| port.contains(kind));
                let wifi = port.contains("wi-fi") || port.contains("wifi");
                if wired || wifi {
                    let output = bounded_command("/sbin/ifconfig", &[&device])
                        .map(|output| String::from_utf8_lossy(&output).into_owned())
                        .unwrap_or_default();
                    let mac = permanent_mac.take().or_else(|| {
                        output.lines().find_map(|line| {
                            line.trim().strip_prefix("ether ").and_then(canonical_mac)
                        })
                    });
                    if let Some(mac) = mac {
                        let active = output.lines().any(|line| line.trim() == "status: active");
                        candidates.push(((!active, !wired), mac));
                    }
                }
                port.clear();
                device.clear();
                permanent_mac = None;
            }
        }
        dedup_sorted_macs(candidates)
    }
}

#[cfg(windows)]
mod windows {
    use super::{canonical_mac, dedup_sorted_macs, is_virtual_windows_adapter};
    use ::windows::{
        Win32::{
            Foundation::ERROR_BUFFER_OVERFLOW,
            NetworkManagement::{
                IpHelper::{
                    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
                    GAA_FLAG_SKIP_UNICAST, GET_ADAPTERS_ADDRESSES_FLAGS, GetAdaptersAddresses,
                    IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH,
                },
                Ndis::IfOperStatusUp,
            },
        },
        core::PWSTR,
    };

    fn pwstr_to_string(value: PWSTR) -> String {
        if value.is_null() {
            return String::new();
        }
        // SAFETY: `value` is a non-null NUL-terminated UTF-16 string inside the `GetAdaptersAddresses` buffer.
        unsafe { value.to_string() }.unwrap_or_default()
    }

    pub(super) fn detected_macs() -> Vec<String> {
        let flags = GET_ADAPTERS_ADDRESSES_FLAGS(
            GAA_FLAG_SKIP_UNICAST.0
                | GAA_FLAG_SKIP_ANYCAST.0
                | GAA_FLAG_SKIP_MULTICAST.0
                | GAA_FLAG_SKIP_DNS_SERVER.0,
        );
        let mut size = 16 * 1024u32;
        let mut buffer = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        for _ in 0..3 {
            // SAFETY: `buffer` is `usize`-aligned and has at least `size` writable bytes.
            let status = unsafe {
                GetAdaptersAddresses(
                    0,
                    flags,
                    None,
                    Some(buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()),
                    &mut size,
                )
            };
            if status == 0 {
                let mut candidates = Vec::new();
                let mut ptr = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
                while !ptr.is_null() {
                    // SAFETY: `ptr` walks the linked list written into `buffer` by `GetAdaptersAddresses`.
                    let adapter = unsafe { &*ptr };
                    let wired = adapter.IfType == IF_TYPE_ETHERNET_CSMACD;
                    let wifi = adapter.IfType == IF_TYPE_IEEE80211;
                    if (wired || wifi) && adapter.PhysicalAddressLength == 6 {
                        let friendly = pwstr_to_string(adapter.FriendlyName);
                        let description = pwstr_to_string(adapter.Description);
                        if !is_virtual_windows_adapter(&friendly, &description) {
                            let b = &adapter.PhysicalAddress[..6];
                            let formatted = format!(
                                "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                                b[0], b[1], b[2], b[3], b[4], b[5]
                            );
                            if let Some(mac) = canonical_mac(&formatted) {
                                let active = adapter.OperStatus == IfOperStatusUp;
                                candidates.push(((!active, !wired), mac));
                            }
                        }
                    }
                    ptr = adapter.Next;
                }
                return dedup_sorted_macs(candidates);
            }
            if status != ERROR_BUFFER_OVERFLOW.0 || size == 0 || size > 4 * 1024 * 1024 {
                break;
            }
            buffer.resize((size as usize).div_ceil(std::mem::size_of::<usize>()), 0);
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_mac_accepts_colons_and_hyphens_and_rejects_invalid() {
        assert_eq!(
            canonical_mac("00-11-22-33-44-AA").as_deref(),
            Some("00:11:22:33:44:aa")
        );
        assert_eq!(
            canonical_mac("aa:bb:cc:dd:ee:ff").as_deref(),
            Some("aa:bb:cc:dd:ee:ff")
        );
        assert_eq!(canonical_mac("00:00:00:00:00:00"), None);
        assert_eq!(canonical_mac("02:00:00:00:00:00"), None);
        assert_eq!(canonical_mac("01:11:22:33:44:55"), None);
        assert_eq!(canonical_mac("not-a-mac"), None);
    }

    #[test]
    fn dedup_sorted_macs_prefers_ethernet_only_when_both_exist() {
        // Active Ethernet + active/inactive Wi-Fi -> Ethernet only
        let sorted = dedup_sorted_macs(vec![
            ((true, true), "cc:dd:ee:ff:00:11".into()),
            ((false, true), "aa:bb:cc:dd:ee:ff".into()),
            ((false, false), "00:11:22:33:44:55".into()),
            ((true, false), "00:11:22:33:44:55".into()),
        ]);
        assert_eq!(sorted, vec!["00:11:22:33:44:55"]);

        // Active Wi-Fi + inactive Ethernet (e.g. MacBook on Wi-Fi with unused Thunderbolt ports) -> active Wi-Fi
        let wifi_only_active = dedup_sorted_macs(vec![
            ((false, true), "aa:bb:cc:dd:ee:ff".into()),
            ((true, false), "00:11:22:33:44:55".into()),
        ]);
        assert_eq!(wifi_only_active, vec!["aa:bb:cc:dd:ee:ff"]);

        // Both inactive -> Ethernet only
        let both_inactive = dedup_sorted_macs(vec![
            ((true, true), "aa:bb:cc:dd:ee:ff".into()),
            ((true, false), "00:11:22:33:44:55".into()),
        ]);
        assert_eq!(both_inactive, vec!["00:11:22:33:44:55"]);
    }

    #[test]
    fn virtual_windows_adapter_filter_skips_virtual_and_keeps_physical() {
        assert!(is_virtual_windows_adapter(
            "vEthernet (WSL)",
            "Hyper-V Virtual Ethernet Adapter"
        ));
        assert!(is_virtual_windows_adapter("Tailscale", "Tailscale Tunnel"));
        assert!(is_virtual_windows_adapter(
            "Bluetooth Network Connection",
            "Bluetooth Device (Personal Area Network)"
        ));
        assert!(!is_virtual_windows_adapter(
            "Ethernet",
            "Realtek PCIe 2.5GbE Family Controller"
        ));
        assert!(!is_virtual_windows_adapter(
            "Wi-Fi",
            "Intel(R) Wi-Fi 6E AX210 160MHz"
        ));
    }
}
