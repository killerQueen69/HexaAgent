//! LocalSend v2.1 per-interface UDP multicast discovery (224.0.0.167:53317) + HTTPS register probe.
use crate::{
    identity::Identity,
    protocol::{
        DeviceType, LOCALSEND_VERSION, MULTICAST_GROUP, MulticastDto, ProtocolType, RegisterDto,
    },
    storage::sanitize_display,
};
use anyhow::Result;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{Semaphore, mpsc},
};
use tokio_util::sync::CancellationToken;

const ANNOUNCE_BURST_MS: [u64; 3] = [100, 500, 2000];
const MAX_CONCURRENT_PROBES: usize = 8;
pub const PEER_LIVENESS_SECS: u64 = 45;

#[derive(Clone, Debug)]
pub struct Peer {
    pub fingerprint: String,
    pub alias: String,
    pub device_model: Option<String>,
    #[allow(dead_code)]
    pub device_type: Option<DeviceType>,
    pub ip: IpAddr,
    pub port: u16,
    pub protocol: ProtocolType,
    pub last_seen: Instant,
}

#[derive(Clone, Debug)]
pub struct LocalInfo {
    pub alias: String,
    pub fingerprint: String,
    pub port: u16,
    pub download: bool,
}

impl LocalInfo {
    pub fn device_model() -> String {
        if cfg!(target_os = "macos") {
            "macOS".into()
        } else if cfg!(windows) {
            "Windows".into()
        } else {
            "Linux".into()
        }
    }

    pub fn multicast_dto(&self) -> MulticastDto {
        MulticastDto {
            alias: self.alias.clone(),
            version: LOCALSEND_VERSION.into(),
            device_model: Some(Self::device_model()),
            device_type: Some(DeviceType::Desktop),
            fingerprint: self.fingerprint.clone(),
            port: self.port,
            protocol: ProtocolType::Https,
            download: self.download,
            announce: true,
        }
    }

    pub fn register_dto(&self) -> RegisterDto {
        RegisterDto {
            alias: self.alias.clone(),
            version: LOCALSEND_VERSION.into(),
            device_model: Some(Self::device_model()),
            device_type: Some(DeviceType::Desktop),
            fingerprint: self.fingerprint.clone(),
            port: self.port,
            protocol: ProtocolType::Https,
            download: self.download,
        }
    }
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

/// Bind one UDP multicast socket per LAN IPv4 interface so announcements leave
/// every active NIC (avoiding macOS/Windows VPN/utun default-route blackholes).
pub fn bind_multicast_sockets(port: u16) -> Vec<Arc<UdpSocket>> {
    let mut sockets = Vec::new();
    for ip in local_lan_ipv4s() {
        match bind_one_v4(port, ip) {
            Ok(sock) => sockets.push(Arc::new(sock)),
            Err(err) => eprintln!("multicast bind skipped on {ip}:{port}: {err}"),
        }
    }
    if sockets.is_empty() {
        match bind_one_v4(port, Ipv4Addr::UNSPECIFIED) {
            Ok(sock) => sockets.push(Arc::new(sock)),
            Err(err) => eprintln!("multicast fallback bind failed on 0.0.0.0:{port}: {err}"),
        }
    }
    sockets
}

fn bind_one_v4(port: u16, interface: Ipv4Addr) -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    let _ = socket.set_reuse_port(true);
    let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
    socket.bind(&bind_addr.into())?;
    socket.join_multicast_v4(&MULTICAST_GROUP, &interface)?;
    if !interface.is_unspecified() {
        socket.set_multicast_if_v4(&interface)?;
    }
    let _ = socket.set_multicast_loop_v4(true);
    let _ = socket.set_multicast_ttl_v4(1);
    socket.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(socket.into())?)
}

/// Spawn UDP multicast listeners across all bound interface sockets; emits
/// discovered peers to `peer_tx` and answers announcements via HTTP register.
pub fn spawn_multicast_listeners(
    sockets: &[Arc<UdpSocket>],
    self_fingerprint: String,
    info_fn: Arc<dyn Fn() -> LocalInfo + Send + Sync>,
    http_client: reqwest::Client,
    peer_tx: mpsc::UnboundedSender<Peer>,
    cancel: CancellationToken,
) {
    let probe_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_PROBES));
    for socket in sockets {
        let socket = Arc::clone(socket);
        let self_fp = self_fingerprint.clone();
        let info_fn = Arc::clone(&info_fn);
        let http_client = http_client.clone();
        let probe_sem = Arc::clone(&probe_sem);
        let peer_tx = peer_tx.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            loop {
                let recv = tokio::select! {
                    _ = cancel.cancelled() => break,
                    res = socket.recv_from(&mut buf) => res,
                };
                let Ok((len, src)) = recv else {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                    }
                    continue;
                };
                let Ok(dto) = serde_json::from_slice::<MulticastDto>(&buf[..len]) else {
                    continue;
                };
                if dto.fingerprint.is_empty() || dto.fingerprint.eq_ignore_ascii_case(&self_fp) {
                    continue;
                }
                let peer = Peer {
                    fingerprint: dto.fingerprint.clone(),
                    alias: sanitize_display(&dto.alias),
                    device_model: dto.device_model.map(|s| sanitize_display(&s)),
                    device_type: dto.device_type,
                    ip: src.ip(),
                    port: dto.port,
                    protocol: dto.protocol,
                    last_seen: Instant::now(),
                };
                let _ = peer_tx.send(peer.clone());

                // LocalSend v2.1 spec: reply to multicast announcements via HTTP register.
                // Gate concurrent replies and reuse the shared unpinned HTTP client.
                let Ok(permit) = Arc::clone(&probe_sem).try_acquire_owned() else {
                    continue;
                };
                let info = info_fn();
                let client = http_client.clone();
                let reply_cancel = cancel.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    tokio::select! {
                        _ = reply_cancel.cancelled() => {}
                        res = probe_peer_with_client(&client, &info, peer.ip, peer.port, peer.protocol) => {
                            if let Err(err) = res {
                                eprintln!("register reply to {}:{} failed: {err}", peer.ip, peer.port);
                            }
                        }
                    }
                });
            }
        });
    }
}

/// Send 3-packet announcement burst out every bound LAN interface socket,
/// optionally notifying `on_done` when the burst finishes.
pub fn spawn_announce_burst(
    sockets: Vec<Arc<UdpSocket>>,
    info: LocalInfo,
    multicast_port: u16,
    on_done: Option<mpsc::UnboundedSender<u64>>,
    scan_seq: u64,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        if let Ok(payload) = serde_json::to_vec(&info.multicast_dto()) {
            let target = SocketAddr::V4(SocketAddrV4::new(MULTICAST_GROUP, multicast_port));
            for delay_ms in ANNOUNCE_BURST_MS {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                }
                for sock in &sockets {
                    let _ = sock.send_to(&payload, target).await;
                }
            }
        }
        if let Some(tx) = on_done {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(600)) => {}
            }
            let _ = tx.send(scan_seq);
        }
    });
}

/// Direct HTTPS/HTTP `POST /api/localsend/v2/register` probe using an existing `reqwest::Client`.
pub async fn probe_peer_with_client(
    client: &reqwest::Client,
    local_info: &LocalInfo,
    ip: IpAddr,
    port: u16,
    protocol: ProtocolType,
) -> Result<Peer> {
    let host = match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    let url = format!(
        "{}://{host}:{port}/api/localsend/v2/register",
        protocol.as_str()
    );
    let resp = client
        .post(&url)
        .timeout(Duration::from_secs(4))
        .json(&local_info.register_dto())
        .send()
        .await?
        .error_for_status()?;
    let info: crate::protocol::InfoDto = resp.json().await?;
    Ok(Peer {
        fingerprint: if info.fingerprint.is_empty() {
            format!("{ip}:{port}")
        } else {
            info.fingerprint
        },
        alias: sanitize_display(&info.alias),
        device_model: info.device_model.map(|s| sanitize_display(&s)),
        device_type: info.device_type,
        ip,
        port,
        protocol,
        last_seen: Instant::now(),
    })
}

/// Direct HTTPS/HTTP `POST /api/localsend/v2/register` probe for pinned favorite targets.
pub async fn probe_peer(
    identity: &Identity,
    local_info: &LocalInfo,
    ip: IpAddr,
    port: u16,
    protocol: ProtocolType,
    expected_fp: Option<String>,
) -> Result<Peer> {
    let client = build_http_client(identity, expected_fp)?;
    probe_peer_with_client(&client, local_info, ip, port, protocol).await
}

/// Quiet liveness check (`GET /api/localsend/v2/info`) reusing the shared unpinned HTTP client.
pub async fn check_peer_alive_with_client(client: &reqwest::Client, peer: &Peer) -> Option<Peer> {
    let host = match peer.ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    let url = format!(
        "{}://{host}:{}/api/localsend/v2/info",
        peer.protocol.as_str(),
        peer.port
    );
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let info: crate::protocol::InfoDto = resp.json().await.ok()?;
    Some(Peer {
        fingerprint: peer.fingerprint.clone(),
        alias: if info.alias.is_empty() {
            peer.alias.clone()
        } else {
            sanitize_display(&info.alias)
        },
        device_model: info
            .device_model
            .map(|s| sanitize_display(&s))
            .or_else(|| peer.device_model.clone()),
        device_type: info.device_type.or(peer.device_type),
        ip: peer.ip,
        port: peer.port,
        protocol: peer.protocol,
        last_seen: Instant::now(),
    })
}

pub fn build_http_client(
    identity: &Identity,
    expected_fp: Option<String>,
) -> Result<reqwest::Client> {
    let max_idle = if expected_fp.is_some() { 1 } else { 2 };
    build_http_client_inner(identity, expected_fp, max_idle)
}

/// Build an HTTP client with idle pooling disabled so non-replayable streaming file uploads
/// always open a fresh TCP+TLS socket instead of failing on a stale keep-alive connection.
pub fn build_upload_client(
    identity: &Identity,
    expected_fp: Option<String>,
) -> Result<reqwest::Client> {
    build_http_client_inner(identity, expected_fp, 0)
}

fn build_http_client_inner(
    identity: &Identity,
    expected_fp: Option<String>,
    max_idle_per_host: usize,
) -> Result<reqwest::Client> {
    let tls_cfg = identity.client_config(expected_fp)?;
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(tls_cfg)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_keepalive_interval(Duration::from_secs(15))
        .tcp_keepalive_retries(6)
        .pool_max_idle_per_host(max_idle_per_host)
        .pool_idle_timeout(Duration::from_secs(10))
        .build()?;
    Ok(client)
}
