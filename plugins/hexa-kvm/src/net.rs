//! Encrypted TLS 1.3 TCP control + ChaCha20-Poly1305 UDP motion transport for Host and Client.
use crate::{
    config::{PeerConfig, ReturnEdge, ScreenEdge},
    platform::{ClientEmulator, os_name},
    wire::{
        InputEvent, TlsIdentity, UdpMotionCipher, WireMsg, compute_auth_mac, random_nonce,
        random_session_id, read_frame, verify_auth_mac, write_frame,
    },
};
use anyhow::{Context, Result, bail};
use rustls::{ClientConnection, Connection, ServerConnection, pki_types::ServerName};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(4);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const PING_INTERVAL: Duration = Duration::from_secs(4);
const PEER_TIMEOUT: Duration = Duration::from_secs(12);
const ROLE_TAG_HOST: u8 = 1;
const ROLE_TAG_CLIENT: u8 = 2;

/// Non-blocking framed TLS wrapper supporting full-duplex reads and writes on one thread.
struct TlsChannel {
    stream: TcpStream,
    conn: Connection,
    rx_buf: Vec<u8>,
    tx_buf: VecDeque<u8>,
}

impl TlsChannel {
    fn from_handshake(mut stream: TcpStream, mut conn: Connection) -> Result<Self> {
        // Accepted sockets from a non-blocking TcpListener inherit non-blocking mode on Windows/macOS.
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        while conn.is_handshaking() {
            conn.complete_io(&mut stream)?;
        }
        Ok(Self {
            stream,
            conn,
            rx_buf: Vec::with_capacity(4096),
            tx_buf: VecDeque::new(),
        })
    }

    fn blocking_send(&mut self, msg: &WireMsg) -> Result<()> {
        let mut raw = Vec::with_capacity(64);
        write_frame(&mut raw, msg)?;
        self.conn.writer().write_all(&raw)?;
        while self.conn.wants_write() {
            self.conn.write_tls(&mut self.stream)?;
        }
        Ok(())
    }

    fn blocking_recv(&mut self) -> Result<WireMsg> {
        let mut tmp = [0u8; 4096];
        loop {
            if let Some(msg) = self.try_decode_one()? {
                return Ok(msg);
            }
            loop {
                match self.conn.reader().read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => self.rx_buf.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e.into()),
                }
            }
            if let Some(msg) = self.try_decode_one()? {
                return Ok(msg);
            }
            while self.conn.wants_write() {
                self.conn.write_tls(&mut self.stream)?;
            }
            let n = self.conn.read_tls(&mut self.stream)?;
            if n == 0 {
                bail!("Peer closed connection during handshake");
            }
            self.conn.process_new_packets()?;
        }
    }

    fn try_decode_one(&mut self) -> Result<Option<WireMsg>> {
        if self.rx_buf.len() < 4 {
            return Ok(None);
        }
        let frame_len = u32::from_be_bytes(self.rx_buf[..4].try_into().unwrap()) as usize;
        if self.rx_buf.len() < 4 + frame_len {
            return Ok(None);
        }
        let total = 4 + frame_len;
        let mut slice = &self.rx_buf[..total];
        let msg = read_frame(&mut slice)?;
        self.rx_buf.drain(..total);
        Ok(Some(msg))
    }

    fn enter_nonblocking(&mut self) -> Result<()> {
        self.stream.set_nonblocking(true)?;
        Ok(())
    }

    fn enqueue(&mut self, msg: &WireMsg) -> Result<()> {
        let mut raw = Vec::with_capacity(64);
        write_frame(&mut raw, msg)?;
        self.tx_buf.extend(raw);
        Ok(())
    }

    /// Drive non-blocking TLS I/O and return any complete decoded frames.
    fn poll(&mut self) -> Result<Vec<WireMsg>> {
        // Flush queued plaintext into rustls
        while !self.tx_buf.is_empty() {
            let (a, _) = self.tx_buf.as_slices();
            let n = self.conn.writer().write(a)?;
            if n == 0 {
                break;
            }
            self.tx_buf.drain(..n);
        }

        // Write TLS records to socket
        while self.conn.wants_write() {
            match self.conn.write_tls(&mut self.stream) {
                Ok(0) => bail!("Peer closed connection"),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }

        // Read TLS records from socket
        loop {
            match self.conn.read_tls(&mut self.stream) {
                Ok(0) => bail!("Peer disconnected"),
                Ok(_) => {
                    self.conn.process_new_packets()?;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }

        // Drain decrypted plaintext
        let mut tmp = [0u8; 4096];
        loop {
            match self.conn.reader().read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => self.rx_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }

        // Decode length-prefixed frames
        let mut out = Vec::new();
        while self.rx_buf.len() >= 4 {
            let frame_len = u32::from_be_bytes(self.rx_buf[..4].try_into().unwrap()) as usize;
            if self.rx_buf.len() < 4 + frame_len {
                break;
            }
            let total = 4 + frame_len;
            let mut slice = &self.rx_buf[..total];
            let msg = read_frame(&mut slice)?;
            self.rx_buf.drain(..total);
            out.push(msg);
        }
        Ok(out)
    }
}

// ---------- Host -> Peer Session ----------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerDisconnectKind {
    /// Peer is powered off, asleep, or not yet listening.
    Offline,
    /// Pairing PIN / shared secret mismatch.
    AuthFailed,
    /// Other unexpected transport error.
    Other(String),
}

#[derive(Clone, Debug)]
pub enum HostNetEvent {
    PeerConnected {
        gen_id: u64,
        peer_id: String,
        remote_name: String,
        remote_os: String,
        remote_fingerprint: String,
    },
    PeerDisconnected {
        gen_id: u64,
        peer_id: String,
        kind: PeerDisconnectKind,
    },
    PeerLeave {
        gen_id: u64,
        peer_id: String,
        pos_norm: u16,
    },
    ClipboardReceived {
        gen_id: u64,
        text: String,
    },
}

#[derive(Clone, Debug)]
pub enum PeerCmd {
    Enter {
        entry_edge: ScreenEdge,
        pos_norm: u16,
    },
    Input(InputEvent),
    ReleaseAll,
    ClipboardText(String),
    ReconnectNow,
    Stop,
}

pub struct PeerLink {
    cmd_tx: mpsc::Sender<PeerCmd>,
    stop: Arc<AtomicBool>,
}

impl PeerLink {
    pub fn spawn(
        gen_id: u64,
        peer: PeerConfig,
        device_name: String,
        local_fingerprint: String,
        pairing_secret: String,
        tls_cfg: Arc<rustls::ClientConfig>,
        event_tx: mpsc::Sender<HostNetEvent>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<PeerCmd>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let _ = thread::Builder::new()
            .name(format!("kvm-peer-{}", peer.id))
            .stack_size(256 * 1024)
            .spawn(move || {
                host_peer_loop(
                    gen_id,
                    peer,
                    device_name,
                    local_fingerprint,
                    pairing_secret,
                    tls_cfg,
                    cmd_rx,
                    event_tx,
                    stop_bg,
                );
            });

        Self { cmd_tx, stop }
    }

    pub fn send(&self, cmd: PeerCmd) {
        let _ = self.cmd_tx.send(cmd);
    }
}

impl Drop for PeerLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.cmd_tx.send(PeerCmd::Stop);
    }
}

fn classify_disconnect(err: &anyhow::Error) -> PeerDisconnectKind {
    let msg = format!("{err:#}");
    if msg.contains("Auth rejected") {
        return PeerDisconnectKind::AuthFailed;
    }
    for cause in err.chain() {
        if let Some(io_err) = cause.downcast_ref::<io::Error>()
            && matches!(
                io_err.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::AddrNotAvailable
            )
        {
            return PeerDisconnectKind::Offline;
        }
    }
    if msg.contains("Keepalive timed out")
        || msg.contains("Peer disconnected")
        || msg.contains("Peer closed connection")
        || msg.contains("Could not resolve")
        || msg.contains("No address resolved")
    {
        return PeerDisconnectKind::Offline;
    }
    PeerDisconnectKind::Other(format!("{err}"))
}

#[allow(clippy::too_many_arguments)]
fn host_peer_loop(
    gen_id: u64,
    peer: PeerConfig,
    device_name: String,
    local_fingerprint: String,
    pairing_secret: String,
    tls_cfg: Arc<rustls::ClientConfig>,
    cmd_rx: mpsc::Receiver<PeerCmd>,
    event_tx: mpsc::Sender<HostNetEvent>,
    stop: Arc<AtomicBool>,
) {
    let mut backoff = Duration::from_secs(1);
    while !stop.load(Ordering::SeqCst) {
        // Drain stale queued commands while disconnected
        while let Ok(cmd) = cmd_rx.try_recv() {
            if matches!(cmd, PeerCmd::Stop) {
                return;
            }
        }

        let mut connected_once = false;
        match run_host_session(
            gen_id,
            &peer,
            &device_name,
            &local_fingerprint,
            &pairing_secret,
            &tls_cfg,
            &cmd_rx,
            &event_tx,
            &stop,
            &mut connected_once,
        ) {
            Ok(()) => return,
            Err(err) => {
                if connected_once {
                    backoff = Duration::from_secs(1);
                }
                let kind = classify_disconnect(&err);
                let _ = event_tx.send(HostNetEvent::PeerDisconnected {
                    gen_id,
                    peer_id: peer.id.clone(),
                    kind: kind.clone(),
                });
                let wait = if kind == PeerDisconnectKind::AuthFailed {
                    Duration::from_secs(6)
                } else {
                    backoff
                };
                let deadline = Instant::now() + wait;
                while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
                    match cmd_rx.recv_timeout(Duration::from_millis(120)) {
                        Ok(PeerCmd::Stop) => return,
                        Ok(PeerCmd::ReconnectNow) => {
                            backoff = Duration::from_secs(1);
                            break;
                        }
                        _ => {}
                    }
                }
                backoff = (backoff + Duration::from_secs(1)).min(Duration::from_secs(4));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_host_session(
    gen_id: u64,
    peer: &PeerConfig,
    device_name: &str,
    local_fingerprint: &str,
    pairing_secret: &str,
    tls_cfg: &Arc<rustls::ClientConfig>,
    cmd_rx: &mpsc::Receiver<PeerCmd>,
    event_tx: &mpsc::Sender<HostNetEvent>,
    stop: &Arc<AtomicBool>,
    connected_once: &mut bool,
) -> Result<()> {
    let addr_str = peer.normalized_socket_addr();
    let sock_addr = addr_str
        .to_socket_addrs()
        .with_context(|| format!("Could not resolve {addr_str}"))?
        .next()
        .context("No address resolved")?;

    let stream = TcpStream::connect_timeout(&sock_addr, CONNECT_TIMEOUT)
        .with_context(|| format!("Connect to {sock_addr} failed"))?;
    let server_name = ServerName::try_from("hexa-kvm.local".to_owned())
        .map_err(|_| anyhow::anyhow!("Invalid SNI name"))?;
    let conn = Connection::Client(ClientConnection::new(Arc::clone(tls_cfg), server_name)?);
    let mut ch = TlsChannel::from_handshake(stream, conn)?;

    // Handshake: Hello -> Hello -> Auth -> AuthResult
    let host_nonce = random_nonce();
    ch.blocking_send(&WireMsg::Hello {
        device_name: device_name.to_owned(),
        os: os_name().to_owned(),
        fingerprint: local_fingerprint.to_owned(),
        nonce: host_nonce,
        udp_port: 0,
    })?;

    let (remote_name, remote_os, remote_fingerprint, client_nonce, _) = match ch.blocking_recv()? {
        WireMsg::Hello {
            device_name,
            os,
            fingerprint,
            nonce,
            udp_port,
        } => (device_name, os, fingerprint, nonce, udp_port),
        _ => bail!("Unexpected handshake response"),
    };

    let mac = compute_auth_mac(pairing_secret, &host_nonce, &client_nonce, ROLE_TAG_HOST);
    ch.blocking_send(&WireMsg::Auth { mac })?;

    let (session_id, peer_udp_port) = match ch.blocking_recv()? {
        WireMsg::AuthResult {
            ok: true,
            session_id,
            udp_port,
            ..
        } => (session_id, udp_port),
        WireMsg::AuthResult {
            ok: false, reason, ..
        } => bail!("Auth rejected: {reason}"),
        _ => bail!("Unexpected auth response"),
    };

    // Optional encrypted UDP fast-path for mouse deltas
    let mut udp_fast: Option<(UdpSocket, SocketAddr, UdpMotionCipher)> = if peer_udp_port > 0 {
        let bind_ip = match sock_addr.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
        };
        UdpSocket::bind((bind_ip, 0)).ok().and_then(|sock| {
            let cipher =
                UdpMotionCipher::derive(pairing_secret, &host_nonce, &client_nonce, session_id)
                    .ok()?;
            Some((sock, SocketAddr::new(sock_addr.ip(), peer_udp_port), cipher))
        })
    } else {
        None
    };

    ch.enter_nonblocking()?;
    *connected_once = true;
    let _ = event_tx.send(HostNetEvent::PeerConnected {
        gen_id,
        peer_id: peer.id.clone(),
        remote_name,
        remote_os,
        remote_fingerprint,
    });

    let mut last_ping = Instant::now();
    let mut last_rx = Instant::now();
    let mut ping_seq = 1u32;

    while !stop.load(Ordering::SeqCst) {
        let mut did_work = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            did_work = true;
            match cmd {
                PeerCmd::Stop => {
                    let _ = ch.enqueue(&WireMsg::ReleaseAll);
                    let _ = ch.poll();
                    return Ok(());
                }
                PeerCmd::Enter {
                    entry_edge,
                    pos_norm,
                } => {
                    ch.enqueue(&WireMsg::Enter {
                        entry_edge,
                        pos_norm,
                    })?;
                }
                PeerCmd::Input(InputEvent::MouseMove { dx, dy }) => {
                    if let Some((sock, dest, cipher)) = udp_fast.as_mut() {
                        if let Ok(pkt) = cipher.seal_move(dx, dy)
                            && sock.send_to(&pkt, *dest).is_err()
                        {
                            ch.enqueue(&WireMsg::Input(InputEvent::MouseMove { dx, dy }))?;
                        }
                    } else {
                        ch.enqueue(&WireMsg::Input(InputEvent::MouseMove { dx, dy }))?;
                    }
                }
                PeerCmd::Input(ev) => {
                    ch.enqueue(&WireMsg::Input(ev))?;
                }
                PeerCmd::ReleaseAll => {
                    ch.enqueue(&WireMsg::ReleaseAll)?;
                }
                PeerCmd::ClipboardText(text) => {
                    let _ = ch.enqueue(&WireMsg::ClipboardText { text });
                }
                PeerCmd::ReconnectNow => {}
            }
        }

        if last_ping.elapsed() >= PING_INTERVAL {
            ch.enqueue(&WireMsg::Ping(ping_seq))?;
            ping_seq = ping_seq.wrapping_add(1);
            last_ping = Instant::now();
            did_work = true;
        }

        let msgs = ch.poll()?;
        if !msgs.is_empty() {
            did_work = true;
            last_rx = Instant::now();
        }
        for msg in msgs {
            match msg {
                WireMsg::Leave { pos_norm } => {
                    let _ = event_tx.send(HostNetEvent::PeerLeave {
                        gen_id,
                        peer_id: peer.id.clone(),
                        pos_norm,
                    });
                }
                WireMsg::ClipboardText { text } => {
                    let _ = event_tx.send(HostNetEvent::ClipboardReceived { gen_id, text });
                }
                WireMsg::Ping(seq) => {
                    ch.enqueue(&WireMsg::Pong(seq))?;
                }
                WireMsg::Pong(_) => {}
                _ => {}
            }
        }

        if last_rx.elapsed() >= PEER_TIMEOUT {
            bail!("Keepalive timed out");
        }

        if !did_work {
            thread::sleep(Duration::from_millis(2));
        }
    }
    Ok(())
}

// ---------- Client Server (Receives Input from Host) ----------

#[derive(Clone, Debug)]
pub enum ClientNetEvent {
    Listening,
    ListenError(String),
    HostConnected { name: String, os: String },
    HostDisconnected,
    RemoteActive(bool),
    ClipboardReceived { text: String },
    RequestClipboardPush,
}

#[derive(Clone, Debug)]
pub enum ClientCmd {
    SendClipboard(String),
    UpdateOptions {
        return_edge: ReturnEdge,
        swap_cmd_ctrl: bool,
    },
    Stop,
}

pub struct ClientServer {
    cmd_tx: mpsc::Sender<ClientCmd>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ClientServer {
    pub fn start(
        port: u16,
        device_name: String,
        pairing_secret: String,
        return_edge: ReturnEdge,
        swap_cmd_ctrl: bool,
        identity: TlsIdentity,
        event_tx: mpsc::Sender<ClientNetEvent>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("kvm-client-server".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                client_server_loop(
                    port,
                    device_name,
                    pairing_secret,
                    return_edge,
                    swap_cmd_ctrl,
                    identity,
                    cmd_rx,
                    event_tx,
                    stop_bg,
                );
            })
            .ok();

        Self {
            cmd_tx,
            stop,
            handle,
        }
    }

    pub fn send(&self, cmd: ClientCmd) {
        let _ = self.cmd_tx.send(cmd);
    }
}

impl Drop for ClientServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.cmd_tx.send(ClientCmd::Stop);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn bind_listener_with_retry(port: u16, stop: &AtomicBool) -> io::Result<Option<TcpListener>> {
    for attempt in 0..10 {
        if stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)) {
            Ok(l) => return Ok(Some(l)),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse && attempt < 9 => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn client_server_loop(
    port: u16,
    device_name: String,
    pairing_secret: String,
    mut return_edge: ReturnEdge,
    mut swap_cmd_ctrl: bool,
    identity: TlsIdentity,
    cmd_rx: mpsc::Receiver<ClientCmd>,
    event_tx: mpsc::Sender<ClientNetEvent>,
    stop: Arc<AtomicBool>,
) {
    let server_cfg = match identity.server_config() {
        Ok(c) => c,
        Err(e) => {
            let _ = event_tx.send(ClientNetEvent::ListenError(format!("TLS init failed: {e}")));
            return;
        }
    };
    let listener = match bind_listener_with_retry(port, &stop) {
        Ok(Some(l)) => l,
        Ok(None) => return,
        Err(e) => {
            let _ = event_tx.send(ClientNetEvent::ListenError(format!(
                "Could not bind TCP :{port}: {e}"
            )));
            return;
        }
    };
    let _ = listener.set_nonblocking(true);
    let _ = event_tx.send(ClientNetEvent::Listening);

    while !stop.load(Ordering::SeqCst) {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ClientCmd::Stop => return,
                ClientCmd::UpdateOptions {
                    return_edge: re,
                    swap_cmd_ctrl: swap,
                } => {
                    return_edge = re;
                    swap_cmd_ctrl = swap;
                }
                ClientCmd::SendClipboard(_) => {}
            }
        }

        match listener.accept() {
            Ok((stream, _peer_addr)) => {
                let _ = handle_client_session(
                    stream,
                    &device_name,
                    &identity.fingerprint,
                    &pairing_secret,
                    &mut return_edge,
                    &mut swap_cmd_ctrl,
                    &server_cfg,
                    &cmd_rx,
                    &event_tx,
                    &stop,
                );
                let _ = event_tx.send(ClientNetEvent::RemoteActive(false));
                let _ = event_tx.send(ClientNetEvent::HostDisconnected);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_client_session(
    stream: TcpStream,
    device_name: &str,
    local_fingerprint: &str,
    pairing_secret: &str,
    return_edge: &mut ReturnEdge,
    swap_cmd_ctrl: &mut bool,
    server_cfg: &Arc<rustls::ServerConfig>,
    cmd_rx: &mpsc::Receiver<ClientCmd>,
    event_tx: &mpsc::Sender<ClientNetEvent>,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    let conn = Connection::Server(ServerConnection::new(Arc::clone(server_cfg))?);
    let mut ch = TlsChannel::from_handshake(stream, conn)?;

    let (host_name, host_os, host_nonce) = match ch.blocking_recv()? {
        WireMsg::Hello {
            device_name,
            os,
            nonce,
            ..
        } => (device_name, os, nonce),
        _ => bail!("Expected Hello from Host"),
    };

    let client_nonce = random_nonce();
    ch.blocking_send(&WireMsg::Hello {
        device_name: device_name.to_owned(),
        os: os_name().to_owned(),
        fingerprint: local_fingerprint.to_owned(),
        nonce: client_nonce,
        udp_port: 0,
    })?;

    let provided_mac = match ch.blocking_recv()? {
        WireMsg::Auth { mac } => mac,
        _ => bail!("Expected Auth frame"),
    };

    if !verify_auth_mac(
        pairing_secret,
        &host_nonce,
        &client_nonce,
        ROLE_TAG_HOST,
        &provided_mac,
    ) {
        let _ = ch.blocking_send(&WireMsg::AuthResult {
            ok: false,
            session_id: 0,
            udp_port: 0,
            reason: "Pairing PIN/secret mismatch".into(),
        });
        bail!("Rejected Host with wrong pairing secret");
    }

    let session_id = random_session_id();
    let udp_sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok();
    let udp_port = udp_sock
        .as_ref()
        .and_then(|s| s.local_addr().ok())
        .map(|a| a.port())
        .unwrap_or(0);

    ch.blocking_send(&WireMsg::AuthResult {
        ok: true,
        session_id,
        udp_port,
        reason: String::new(),
    })?;

    let emulator = Arc::new(Mutex::new(ClientEmulator::new(
        *return_edge,
        *swap_cmd_ctrl,
    )?));

    // Spawn encrypted UDP motion receiver thread sharing `emulator`
    let session_stop = Arc::new(AtomicBool::new(false));
    let (leave_tx, leave_rx) = mpsc::channel::<u16>();
    let udp_handle = if let Some(sock) = udp_sock
        && let Ok(mut cipher) =
            UdpMotionCipher::derive(pairing_secret, &host_nonce, &client_nonce, session_id)
    {
        let _ = sock.set_read_timeout(Some(Duration::from_millis(120)));
        let emu_bg = Arc::clone(&emulator);
        let stop_bg = Arc::clone(&session_stop);
        let leave_bg = leave_tx.clone();
        let ev_bg = event_tx.clone();
        thread::Builder::new()
            .name("kvm-client-udp".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut buf = [0u8; 64];
                while !stop_bg.load(Ordering::SeqCst) {
                    match sock.recv(&mut buf) {
                        Ok(n) => {
                            if let Some((dx, dy)) = cipher.open_move(&buf[..n]) {
                                let leave = emu_bg
                                    .lock()
                                    .unwrap()
                                    .apply(InputEvent::MouseMove { dx, dy });
                                if let Some(pos_norm) = leave {
                                    let _ = leave_bg.send(pos_norm);
                                    let _ = ev_bg.send(ClientNetEvent::RemoteActive(false));
                                    let _ = ev_bg.send(ClientNetEvent::RequestClipboardPush);
                                }
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => break,
                    }
                }
            })
            .ok()
    } else {
        None
    };

    ch.enter_nonblocking()?;
    let _ = event_tx.send(ClientNetEvent::HostConnected {
        name: host_name,
        os: host_os,
    });

    let mut last_rx = Instant::now();
    let mut last_ping = Instant::now();
    let mut ping_seq = 1u32;

    let session_res = (|| -> Result<()> {
        while !stop.load(Ordering::SeqCst) {
            let mut did_work = false;

            while let Ok(cmd) = cmd_rx.try_recv() {
                did_work = true;
                match cmd {
                    ClientCmd::Stop => return Ok(()),
                    ClientCmd::SendClipboard(text) => {
                        let _ = ch.enqueue(&WireMsg::ClipboardText { text });
                    }
                    ClientCmd::UpdateOptions {
                        return_edge: re,
                        swap_cmd_ctrl: swap,
                    } => {
                        *return_edge = re;
                        *swap_cmd_ctrl = swap;
                        emulator.lock().unwrap().set_options(re, swap);
                    }
                }
            }

            while let Ok(pos_norm) = leave_rx.try_recv() {
                did_work = true;
                ch.enqueue(&WireMsg::Leave { pos_norm })?;
            }

            if last_ping.elapsed() >= PING_INTERVAL {
                ch.enqueue(&WireMsg::Ping(ping_seq))?;
                ping_seq = ping_seq.wrapping_add(1);
                last_ping = Instant::now();
                did_work = true;
            }

            let msgs = ch.poll()?;
            if !msgs.is_empty() {
                did_work = true;
                last_rx = Instant::now();
            }
            for msg in msgs {
                match msg {
                    WireMsg::Enter {
                        entry_edge,
                        pos_norm,
                    } => {
                        emulator.lock().unwrap().enter(entry_edge, pos_norm);
                        let _ = event_tx.send(ClientNetEvent::RemoteActive(true));
                    }
                    WireMsg::Input(ev) => {
                        let leave = emulator.lock().unwrap().apply(ev);
                        if let Some(pos_norm) = leave {
                            ch.enqueue(&WireMsg::Leave { pos_norm })?;
                            let _ = event_tx.send(ClientNetEvent::RemoteActive(false));
                            let _ = event_tx.send(ClientNetEvent::RequestClipboardPush);
                        }
                    }
                    WireMsg::ReleaseAll => {
                        emulator.lock().unwrap().release_all();
                        let _ = event_tx.send(ClientNetEvent::RemoteActive(false));
                    }
                    WireMsg::ClipboardText { text } => {
                        let _ = event_tx.send(ClientNetEvent::ClipboardReceived { text });
                    }
                    WireMsg::Ping(seq) => {
                        ch.enqueue(&WireMsg::Pong(seq))?;
                    }
                    WireMsg::Pong(_) => {}
                    _ => {}
                }
            }

            if last_rx.elapsed() >= PEER_TIMEOUT {
                bail!("Host keepalive timed out");
            }
            if !did_work {
                thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(())
    })();

    session_stop.store(true, Ordering::SeqCst);
    emulator.lock().unwrap().release_all();
    if let Some(h) = udp_handle {
        let _ = h.join();
    }
    let _ = ROLE_TAG_CLIENT;
    session_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn tls_nonblocking_accept_handshake_and_exchange() {
        let dir = std::env::temp_dir().join(format!(
            "hexa-kvm-tls-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let id = TlsIdentity::load_or_generate(&dir).unwrap();
        let srv_cfg = id.server_config().unwrap();
        let cli_cfg = id.client_config().unwrap();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let srv = thread::spawn(move || {
            let stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("accept failed: {e}"),
                }
            };
            let conn = Connection::Server(ServerConnection::new(srv_cfg).unwrap());
            let mut ch = TlsChannel::from_handshake(stream, conn).unwrap();
            let msg = ch.blocking_recv().unwrap();
            assert!(matches!(msg, WireMsg::Hello { .. }));
            ch.blocking_send(&WireMsg::Hello {
                device_name: "client".into(),
                os: "test".into(),
                fingerprint: "CCDD".into(),
                nonce: [2u8; 16],
                udp_port: 0,
            })
            .unwrap();
        });

        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let sni = ServerName::try_from("hexa-kvm.local".to_owned()).unwrap();
        let conn = Connection::Client(ClientConnection::new(cli_cfg, sni).unwrap());
        let mut ch = TlsChannel::from_handshake(stream, conn).unwrap();
        ch.blocking_send(&WireMsg::Hello {
            device_name: "host".into(),
            os: "test".into(),
            fingerprint: "AABB".into(),
            nonce: [1u8; 16],
            udp_port: 0,
        })
        .unwrap();
        let reply = ch.blocking_recv().unwrap();
        assert!(matches!(reply, WireMsg::Hello { ref device_name, .. } if device_name == "client"));
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
