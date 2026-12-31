//! Lightweight UDP multicast LAN discovery for Hexa-KVM devices.
use crate::config::DeviceRole;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub const DISCOVERY_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 77, 75);
pub const DISCOVERY_PORT: u16 = 4243;
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(8);
const IFACE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
pub const PEER_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BeaconPacket {
    pub proto: u8,
    pub fingerprint: String,
    pub name: String,
    pub role: DeviceRole,
    pub os: String,
    pub port: u16,
    #[serde(default)]
    pub probe: bool,
}

#[derive(Clone, Debug)]
pub struct DiscoveredDevice {
    pub fingerprint: String,
    pub name: String,
    pub role: DeviceRole,
    pub os: String,
    pub ip: IpAddr,
    pub port: u16,
    pub last_seen: Instant,
}

#[derive(Clone, Debug)]
pub struct LocalBeaconInfo {
    pub fingerprint: String,
    pub name: String,
    pub role: DeviceRole,
    pub os: String,
    pub port: u16,
}

pub fn local_lan_ipv4s() -> Vec<Ipv4Addr> {
    let mut ips = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            if let IpAddr::V4(v4) = iface.ip()
                && !v4.is_link_local()
                && !ips.contains(&v4)
            {
                ips.push(v4);
            }
        }
    }
    ips.sort();
    ips.dedup();
    ips
}

pub struct DiscoveryService {
    info: Arc<Mutex<LocalBeaconInfo>>,
    stop: Arc<AtomicBool>,
    scan_flag: Arc<AtomicBool>,
}

impl DiscoveryService {
    pub fn start(info: LocalBeaconInfo, tx: mpsc::Sender<DiscoveredDevice>) -> Self {
        let info = Arc::new(Mutex::new(info));
        let stop = Arc::new(AtomicBool::new(false));
        let scan_flag = Arc::new(AtomicBool::new(true));

        let info_bg = Arc::clone(&info);
        let stop_bg = Arc::clone(&stop);
        let scan_bg = Arc::clone(&scan_flag);

        let _ = thread::Builder::new()
            .name("kvm-discovery".into())
            .stack_size(128 * 1024)
            .spawn(move || run_discovery(info_bg, stop_bg, scan_bg, tx));

        Self {
            info,
            stop,
            scan_flag,
        }
    }

    pub fn update_info(&self, next: LocalBeaconInfo) {
        *self.info.lock().unwrap() = next;
        self.scan_flag.store(true, Ordering::SeqCst);
    }

    pub fn trigger_scan(&self) {
        self.scan_flag.store(true, Ordering::SeqCst);
    }
}

impl Drop for DiscoveryService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn bind_multicast_socket() -> Option<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    let _ = sock.set_reuse_address(true);
    #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
    let _ = sock.set_reuse_port(true);
    let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT);
    sock.bind(&bind_addr.into()).ok()?;
    let mut joined = false;
    for ip in local_lan_ipv4s() {
        if sock.join_multicast_v4(&DISCOVERY_GROUP, &ip).is_ok() {
            joined = true;
        }
    }
    if !joined {
        let _ = sock.join_multicast_v4(&DISCOVERY_GROUP, &Ipv4Addr::UNSPECIFIED);
    }
    let _ = sock.set_multicast_loop_v4(false);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));
    Some(sock.into())
}

fn send_beacon(info: &LocalBeaconInfo, probe: bool) {
    let pkt = BeaconPacket {
        proto: 1,
        fingerprint: info.fingerprint.clone(),
        name: info.name.clone(),
        role: info.role,
        os: info.os.clone(),
        port: info.port,
        probe,
    };
    let Ok(bytes) = serde_json::to_vec(&pkt) else {
        return;
    };
    let dest = SocketAddr::from((DISCOVERY_GROUP, DISCOVERY_PORT));
    let ips = local_lan_ipv4s();
    if ips.is_empty() {
        if let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
            let _ = sock.send_to(&bytes, dest);
        }
        return;
    }
    for ip in ips {
        if let Ok(sock) = UdpSocket::bind((ip, 0)) {
            let _ = sock.set_multicast_ttl_v4(2);
            let _ = sock.send_to(&bytes, dest);
        }
    }
}

fn run_discovery(
    info: Arc<Mutex<LocalBeaconInfo>>,
    stop: Arc<AtomicBool>,
    scan_flag: Arc<AtomicBool>,
    tx: mpsc::Sender<DiscoveredDevice>,
) {
    let mut last_ips = local_lan_ipv4s();
    let mut sock = bind_multicast_socket();
    let mut buf = [0u8; 2048];
    let mut last_announce = Instant::now() - ANNOUNCE_INTERVAL;
    let mut last_iface_check = Instant::now();

    while !stop.load(Ordering::SeqCst) {
        // Re-bind multicast sockets when network interfaces come up after cold boot or sleep/wake.
        if last_iface_check.elapsed() >= IFACE_CHECK_INTERVAL {
            last_iface_check = Instant::now();
            let cur_ips = local_lan_ipv4s();
            if cur_ips != last_ips || (sock.is_none() && !cur_ips.is_empty()) {
                last_ips = cur_ips;
                sock = bind_multicast_socket();
                scan_flag.store(true, Ordering::SeqCst);
            }
        }
        if scan_flag.swap(false, Ordering::SeqCst) || last_announce.elapsed() >= ANNOUNCE_INTERVAL {
            let snapshot = info.lock().unwrap().clone();
            send_beacon(&snapshot, true);
            last_announce = Instant::now();
        }
        let Some(sock_ref) = sock.as_ref() else {
            thread::sleep(Duration::from_millis(300));
            continue;
        };
        match sock_ref.recv_from(&mut buf) {
            Ok((n, src)) => {
                let Ok(pkt) = serde_json::from_slice::<BeaconPacket>(&buf[..n]) else {
                    continue;
                };
                if pkt.proto != 1 || pkt.port == 0 {
                    continue;
                }
                let local = info.lock().unwrap().clone();
                if pkt.fingerprint == local.fingerprint {
                    continue;
                }
                if pkt.probe {
                    send_beacon(&local, false);
                }
                let _ = tx.send(DiscoveredDevice {
                    fingerprint: pkt.fingerprint,
                    name: sanitize_name(&pkt.name),
                    role: pkt.role,
                    os: sanitize_name(&pkt.os),
                    ip: src.ip(),
                    port: pkt.port,
                    last_seen: Instant::now(),
                });
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => {
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn sanitize_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(48)
        .collect::<String>()
        .trim()
        .to_owned()
}
