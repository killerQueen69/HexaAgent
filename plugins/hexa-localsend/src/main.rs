//! Self-contained LocalSend v2.1 external sidecar plugin for HexaAgent.
//! Runs on a single-thread Tokio runtime (`max_blocking_threads(4)`) for minimal idle RSS.
mod client;
mod discovery;
mod identity;
mod protocol;
mod server;
mod storage;
mod ui;
mod webrtc;

use anyhow::Result;
use client::{QueuedFile, SendProgress, collect_paths};
use discovery::{
    PEER_LIVENESS_SECS, Peer, bind_multicast_sockets, build_http_client,
    check_peer_alive_with_client, local_lan_ipv4s, probe_peer, probe_peer_with_client,
    spawn_announce_burst, spawn_multicast_listeners,
};
use identity::Identity;
use protocol::{
    FileDto, HOST_PROTOCOL_VERSION, HaEntityKind, HaEntitySpec, HostMessage, NotifyAction,
    PluginMessage, PluginTrayItem, ProtocolType, Tone,
};
use server::{
    PrepareDecision, ServerEvent, ServerShared, SharedWebFile, is_text_message, spawn_https_server,
};
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};
use storage::{FavoritePeer, Settings, load_favorites, save_favorites};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use ui::{
    ActiveProgress, PendingOfferView, RecentItem, RecentKind, SubView, TrayBuildInput,
    TrayPendingView, UiState, build_document, build_tray_items, format_transfer_detail,
    human_bytes, single_line_preview,
};
use uuid::Uuid;

struct PendingOffer {
    session_id: String,
    sender_alias: String,
    sender_ip: IpAddr,
    files: Vec<FileDto>,
    selected: HashSet<String>,
    decision_tx: Option<oneshot::Sender<PrepareDecision>>,
}

struct TrayPendingSend {
    summary: String,
    files: Vec<QueuedFile>,
    total_bytes: u64,
}

struct PendingClipboardReq {
    req_id: String,
    target_fp: Option<String>,
    from_tray: bool,
}

const MAX_PEERS: usize = 128;
const MAX_QUEUE_FILES: usize = 2000;
const NOTICE_TTL: Duration = Duration::from_secs(6);
const ERROR_NOTICE_TTL: Duration = Duration::from_secs(10);
const CLIPBOARD_BANNER_TTL: Duration = Duration::from_secs(30);
const RECEIVED_BANNER_TTL: Duration = Duration::from_secs(30);

/// On macOS, `xzone_malloc` retains freed >=16 KB buffers in `Malloc Small` slabs and ignores
/// `malloc_zone_pressure_relief`. Routing page-sized+ allocations directly through `mmap`/`munmap`
/// returns burst transfer/TLS/I/O buffers immediately to the kernel when transfers finish.
#[cfg(target_os = "macos")]
mod macos_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::ffi::c_void;

    #[cfg(target_arch = "aarch64")]
    const PAGE: usize = 16_384;
    #[cfg(not(target_arch = "aarch64"))]
    const PAGE: usize = 4_096;
    const THRESHOLD: usize = 16_384;

    const PROT_RW: i32 = 0x3;
    const MAP_PRIVATE_ANON: i32 = 0x1002;
    const MAP_FAILED: *mut c_void = !0usize as *mut c_void;

    unsafe extern "C" {
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            off: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    #[inline]
    const fn round_up(size: usize) -> Option<usize> {
        let mask = PAGE - 1;
        match size.checked_add(mask) {
            Some(v) => Some(v & !mask),
            None => None,
        }
    }

    #[inline]
    const fn use_mmap(layout: Layout) -> bool {
        layout.size() >= THRESHOLD && layout.align() <= PAGE
    }

    pub struct MmapThresholdAllocator;

    unsafe impl GlobalAlloc for MmapThresholdAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if use_mmap(layout) {
                let Some(len) = round_up(layout.size()) else {
                    return std::ptr::null_mut();
                };
                let ptr =
                    unsafe { mmap(std::ptr::null_mut(), len, PROT_RW, MAP_PRIVATE_ANON, -1, 0) };
                if ptr == MAP_FAILED {
                    std::ptr::null_mut()
                } else {
                    ptr.cast::<u8>()
                }
            } else {
                unsafe { System.alloc(layout) }
            }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            if use_mmap(layout) {
                unsafe { self.alloc(layout) }
            } else {
                unsafe { System.alloc_zeroed(layout) }
            }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if use_mmap(layout) {
                if let Some(len) = round_up(layout.size()) {
                    unsafe {
                        munmap(ptr.cast::<c_void>(), len);
                    }
                }
            } else {
                unsafe { System.dealloc(ptr, layout) }
            }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let old_mmap = use_mmap(layout);
            let Ok(new_layout) = Layout::from_size_align(new_size, layout.align()) else {
                return std::ptr::null_mut();
            };
            let new_mmap = use_mmap(new_layout);
            if old_mmap && new_mmap && round_up(layout.size()) == round_up(new_size) {
                return ptr;
            }
            if !old_mmap && !new_mmap {
                return unsafe { System.realloc(ptr, layout, new_size) };
            }
            let next = unsafe { self.alloc(new_layout) };
            if !next.is_null() {
                unsafe {
                    std::ptr::copy_nonoverlapping(ptr, next, layout.size().min(new_size));
                    self.dealloc(ptr, layout);
                }
            }
            next
        }
    }

    #[global_allocator]
    static ALLOC: MmapThresholdAllocator = MmapThresholdAllocator;
}

struct App {
    data_dir: PathBuf,
    identity: Identity,
    http_client: reqwest::Client,
    settings: Settings,
    favorites: Vec<FavoritePeer>,
    shared: Arc<ServerShared>,
    server_cancel: CancellationToken,
    multicast_cancel: CancellationToken,
    server_listening: bool,
    multicast_sockets: Vec<Arc<tokio::net::UdpSocket>>,
    bound_ips: Vec<Ipv4Addr>,
    scan_seq: u64,
    scanning: bool,
    scan_done_tx: mpsc::UnboundedSender<u64>,
    peers: HashMap<String, Peer>,
    selected_peer: Option<String>,
    had_peer_selection: bool,
    queue: Vec<QueuedFile>,
    last_share_at: Option<tokio::time::Instant>,
    tray_pending: Option<TrayPendingSend>,
    last_tray: Option<(Vec<PluginTrayItem>, bool)>,
    notify_send_result: bool,
    send_from_tray: bool,
    pending_offer: Option<PendingOffer>,
    active_progress: Option<ActiveProgress>,
    transfer_started_at: Option<std::time::Instant>,
    send_cancel: Option<CancellationToken>,
    active_send_session: Option<(IpAddr, String)>,
    remote_cancelled_session: Option<String>,
    pending_clipboard_req: Option<PendingClipboardReq>,
    subview: SubView,
    manual_addr: String,
    target_pin: String,
    show_manual: bool,
    show_recent: bool,
    recent: Vec<RecentItem>,
    latest_clipboard: Option<(String, String, tokio::time::Instant)>,
    latest_received: Option<(String, PathBuf, tokio::time::Instant)>,
    auto_copy_next_text: bool,
    status_tone: Tone,
    status_title: String,
    status_detail: String,
    last_status: Option<(String, Tone, String)>,
    notice: Option<(Tone, String, tokio::time::Instant)>,
    peer_tx: mpsc::UnboundedSender<Peer>,
    send_tx: mpsc::UnboundedSender<SendProgress>,
}

fn emit(msg: &PluginMessage) {
    if let Ok(line) = serde_json::to_string(msg) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn main() -> Result<()> {
    identity::ensure_crypto_provider();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(4)
        .build()?;
    rt.block_on(async_main())
}

async fn async_main() -> Result<()> {
    // Dedicated tiny reader thread for host NDJSON commands on stdin.
    let (host_tx, mut host_rx) = mpsc::unbounded_channel::<Option<HostMessage>>();
    std::thread::Builder::new()
        .name("stdin-ndjson".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = stdin.lock();
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = host_tx.send(None);
                        break;
                    }
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(msg) = serde_json::from_str::<HostMessage>(trimmed) {
                            let is_shutdown = matches!(msg, HostMessage::Shutdown);
                            let _ = host_tx.send(Some(msg));
                            if is_shutdown {
                                break;
                            }
                        }
                    }
                }
            }
        })?;

    // Wait for `init` from host (fallback to current dir if run standalone for debugging).
    let data_dir = match tokio::time::timeout(Duration::from_secs(5), host_rx.recv()).await {
        Ok(Some(Some(HostMessage::Init { data_dir, .. }))) => PathBuf::from(data_dir),
        Ok(Some(Some(HostMessage::Shutdown))) | Ok(Some(None)) | Ok(None) => return Ok(()),
        _ => PathBuf::from("."),
    };

    let identity = Identity::load_or_generate(&data_dir)?;
    let settings = Settings::load(&data_dir);
    let favorites = load_favorites(&data_dir);

    let (server_tx, mut server_rx) = mpsc::unbounded_channel::<ServerEvent>();
    let (peer_tx, mut peer_rx) = mpsc::unbounded_channel::<Peer>();
    let (peer_dead_tx, mut peer_dead_rx) = mpsc::unbounded_channel::<String>();
    let (send_tx, mut send_rx) = mpsc::unbounded_channel::<SendProgress>();
    let (scan_done_tx, mut scan_done_rx) = mpsc::unbounded_channel::<u64>();

    let http_client = build_http_client(&identity, None)?;
    let shared = ServerShared::new(identity.clone(), settings.clone(), server_tx);
    let mut app = App {
        data_dir,
        identity,
        http_client,
        settings,
        favorites,
        shared,
        server_cancel: CancellationToken::new(),
        multicast_cancel: CancellationToken::new(),
        server_listening: false,
        multicast_sockets: Vec::new(),
        bound_ips: Vec::new(),
        scan_seq: 0,
        scanning: false,
        scan_done_tx,
        peers: HashMap::new(),
        selected_peer: None,
        had_peer_selection: false,
        queue: Vec::new(),
        last_share_at: None,
        tray_pending: None,
        last_tray: None,
        notify_send_result: false,
        send_from_tray: false,
        pending_offer: None,
        active_progress: None,
        transfer_started_at: None,
        send_cancel: None,
        active_send_session: None,
        remote_cancelled_session: None,
        pending_clipboard_req: None,
        subview: SubView::Transfer,
        manual_addr: String::new(),
        target_pin: String::new(),
        show_manual: false,
        show_recent: false,
        recent: Vec::new(),
        latest_clipboard: None,
        latest_received: None,
        auto_copy_next_text: false,
        status_tone: Tone::Ok,
        status_title: "Ready".into(),
        status_detail: String::new(),
        last_status: None,
        notice: None,
        peer_tx,
        send_tx,
    };

    app.start_network().await;
    emit(&PluginMessage::Ready {
        protocol: HOST_PROTOCOL_VERSION,
        status: format!("Listening :{}", app.settings.port),
    });
    app.register_ha();
    app.probe_favorites();
    app.emit_status_and_ui();

    let mut stale_tick = tokio::time::interval(Duration::from_secs(15));
    stale_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_tick_wall = SystemTime::now();
    let mut last_multicast_refresh = tokio::time::Instant::now();

    loop {
        let banner_expiry = app.next_banner_expiry();
        tokio::select! {
            msg = host_rx.recv() => {
                match msg {
                    None | Some(None) | Some(Some(HostMessage::Shutdown)) => break,
                    Some(Some(host_msg)) => app.handle_host(host_msg).await,
                }
            }
            Some(peer) = peer_rx.recv() => {
                app.upsert_peer(peer);
                app.emit_status_and_ui();
            }
            Some(dead_fp) = peer_dead_rx.recv() => {
                let is_fav = app.favorites.iter().any(|f| f.fingerprint == dead_fp);
                if !is_fav && app.peers.remove(&dead_fp).is_some() {
                    if app.selected_peer.as_deref() == Some(dead_fp.as_str()) {
                        app.selected_peer = None;
                    }
                    app.emit_status_and_ui();
                }
            }
            Some(ev) = server_rx.recv() => {
                app.handle_server_event(ev);
                app.emit_status_and_ui();
            }
            Some(prog) = send_rx.recv() => {
                app.handle_send_progress(prog);
                app.emit_status_and_ui();
            }
            Some(seq) = scan_done_rx.recv() => {
                if seq == app.scan_seq && app.scanning {
                    app.scanning = false;
                    if app.server_listening && app.active_progress.is_none() {
                        app.status_tone = Tone::Ok;
                        app.status_detail = format!(
                            "Alias: {} · {} peer(s) found",
                            app.settings.alias,
                            app.peers.len()
                        );
                    }
                    app.emit_status_and_ui();
                }
            }
            _ = stale_tick.tick() => {
                let now_wall = SystemTime::now();
                let now_mono = tokio::time::Instant::now();
                let wall_jumped = now_wall
                    .duration_since(last_tick_wall)
                    .map(|d| d > Duration::from_secs(30))
                    .unwrap_or(false);
                last_tick_wall = now_wall;

                let ips_changed = local_lan_ipv4s() != app.bound_ips;
                let idle_refresh =
                    now_mono.saturating_duration_since(last_multicast_refresh) >= Duration::from_secs(120);
                if ips_changed || wall_jumped {
                    app.rebind_multicast(true);
                    last_multicast_refresh = now_mono;
                } else if idle_refresh {
                    app.rebind_multicast(false);
                    last_multicast_refresh = now_mono;
                }

                // Reclaim any abandoned receive session that stopped sending data.
                app.shared.expire_stale_session().await;
                // Quietly probe peers silent for >= PEER_LIVENESS_SECS instead of blindly
                // dropping them (LocalSend apps only multicast on startup/refresh).
                let to_check: Vec<Peer> = app
                    .peers
                    .values()
                    .filter(|p| p.last_seen.elapsed() >= Duration::from_secs(PEER_LIVENESS_SECS))
                    .cloned()
                    .collect();
                for peer in to_check {
                    let client = app.http_client.clone();
                    let alive_tx = app.peer_tx.clone();
                    let dead_tx = peer_dead_tx.clone();
                    tokio::spawn(async move {
                        if let Some(fresh) = check_peer_alive_with_client(&client, &peer).await {
                            let _ = alive_tx.send(fresh);
                        } else {
                            let _ = dead_tx.send(peer.fingerprint);
                        }
                    });
                }
            }
            _ = async {
                if let Some(at) = banner_expiry {
                    tokio::time::sleep_until(at).await;
                }
            }, if banner_expiry.is_some() => {
                if let Some(at) = banner_expiry
                    && app.expire_banners(tokio::time::Instant::now().max(at))
                {
                    app.emit_status_and_ui();
                }
            }
        }
    }

    app.shutdown().await;
    Ok(())
}

impl App {
    async fn start_network(&mut self) {
        self.server_cancel.cancel();
        self.server_cancel = CancellationToken::new();
        let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), self.settings.port);
        match spawn_https_server(bind, Arc::clone(&self.shared), self.server_cancel.clone()).await {
            Ok(_) => {
                self.server_listening = true;
                self.status_tone = Tone::Ok;
                self.status_title = format!("Listening on :{}", self.settings.port);
                self.status_detail = format!("Alias: {}", self.settings.alias);
            }
            Err(err) => {
                self.server_listening = false;
                self.status_tone = Tone::Error;
                self.status_title = format!("Port {} unavailable", self.settings.port);
                self.status_detail = format!("{err}");
            }
        }

        self.rebind_multicast(true);
    }

    /// Rebind UDP multicast sockets without touching the HTTPS server or active transfers.
    fn rebind_multicast(&mut self, announce: bool) {
        self.multicast_cancel.cancel();
        self.multicast_cancel = CancellationToken::new();
        let sockets = bind_multicast_sockets(self.settings.port);
        self.bound_ips = local_lan_ipv4s();
        if !sockets.is_empty() {
            let shared_ref = Arc::clone(&self.shared);
            spawn_multicast_listeners(
                &sockets,
                self.identity.fingerprint.clone(),
                Arc::new(move || shared_ref.local_info()),
                self.http_client.clone(),
                self.peer_tx.clone(),
                self.multicast_cancel.clone(),
            );
            if announce {
                self.scan_seq = self.scan_seq.wrapping_add(1);
                spawn_announce_burst(
                    sockets.clone(),
                    self.shared.local_info(),
                    self.settings.port,
                    None,
                    self.scan_seq,
                    self.multicast_cancel.clone(),
                );
            }
        }
        self.multicast_sockets = sockets;
    }

    async fn shutdown(&mut self) {
        if let Some(cancel) = self.send_cancel.take() {
            cancel.cancel();
        }
        self.shared.cancel_active().await;
        self.multicast_cancel.cancel();
        self.server_cancel.cancel();
    }

    fn register_ha(&self) {
        emit(&PluginMessage::HaRegister {
            entities: build_ha_entities(&self.settings),
            plugin_switch: self.settings.ha_expose_plugin_switch,
        });
    }

    fn sync_shared_settings(&self) {
        *self.shared.settings.write().unwrap() = self.settings.clone();
        let _ = self.settings.save(&self.data_dir);
    }

    fn sync_web_files(&self) {
        let list: Vec<SharedWebFile> = self
            .queue
            .iter()
            .map(|q| SharedWebFile {
                id: q.id.clone(),
                name: q.display_name.clone(),
                size: q.size,
                path: q.path.clone(),
            })
            .collect();
        *self.shared.web_files.write().unwrap() = list;
    }

    fn upsert_peer(&mut self, peer: Peer) {
        let fp = peer.fingerprint.clone();
        if !self.peers.contains_key(&fp) && self.peers.len() >= MAX_PEERS {
            let victim = self
                .peers
                .iter()
                .filter(|(k, _)| !self.favorites.iter().any(|f| f.fingerprint == **k))
                .min_by_key(|(_, p)| p.last_seen)
                .map(|(k, _)| k.clone());
            if let Some(old_fp) = victim {
                self.peers.remove(&old_fp);
                if self.selected_peer.as_deref() == Some(old_fp.as_str()) {
                    self.selected_peer = None;
                }
            }
        }
        self.peers.insert(fp.clone(), peer);
        if !self.had_peer_selection && self.selected_peer.is_none() {
            self.selected_peer = Some(fp);
            self.had_peer_selection = true;
        }
        if self.scanning && self.server_listening {
            self.status_tone = Tone::Ok;
            self.status_detail = format!(
                "Alias: {} · {} peer(s) found",
                self.settings.alias,
                self.peers.len()
            );
        }
    }

    fn probe_favorites(&self) {
        let info = self.shared.local_info();
        for fav in &self.favorites {
            let Ok(ip) = fav.ip.parse::<IpAddr>() else {
                continue;
            };
            let id = self.identity.clone();
            let info = info.clone();
            let tx = self.peer_tx.clone();
            let port = fav.port;
            let fp = fav.fingerprint.clone();
            tokio::spawn(async move {
                if let Ok(peer) =
                    probe_peer(&id, &info, ip, port, ProtocolType::Https, Some(fp)).await
                {
                    let _ = tx.send(peer);
                }
            });
        }
    }

    fn emit_status_and_ui(&mut self) {
        let mut peers: Vec<Peer> = self.peers.values().cloned().collect();
        peers.sort_by(|a, b| a.alias.cmp(&b.alias));

        let badge: String = if self.active_progress.is_some() {
            "Transferring".into()
        } else if self.pending_offer.is_some() {
            "Incoming".into()
        } else if !self.settings.receive_enabled {
            "Send only".into()
        } else {
            "Online".into()
        };
        let detail = format!("{} peer(s) on LAN", peers.len());
        let status_key = (badge.clone(), self.status_tone, detail.clone());
        if self.last_status.as_ref() != Some(&status_key) {
            self.last_status = Some(status_key);
            emit(&PluginMessage::Status {
                badge,
                tone: self.status_tone,
                detail,
            });
        }

        let ip_str = self
            .pending_offer
            .as_ref()
            .map(|o| o.sender_ip.to_string())
            .unwrap_or_default();
        let pending_view = self.pending_offer.as_ref().map(|o| PendingOfferView {
            sender_alias: &o.sender_alias,
            sender_ip: &ip_str,
            files: &o.files,
            selected: &o.selected,
        });

        let doc = build_document(&UiState {
            subview: self.subview,
            settings: &self.settings,
            server_listening: self.server_listening,
            scanning: self.scanning,
            status_title: &self.status_title,
            status_detail: &self.status_detail,
            notice: self.notice.as_ref().map(|(t, m, _)| (*t, m.as_str())),
            received_clipboard: self
                .latest_clipboard
                .as_ref()
                .map(|(s, t, _)| (s.as_str(), t.as_str())),
            received_folder: self
                .latest_received
                .as_ref()
                .map(|(t, p, _)| (t.as_str(), p.as_path())),
            pending_offer: pending_view,
            progress: self.active_progress.as_ref(),
            queue: &self.queue,
            peers: &peers,
            favorites: &self.favorites,
            selected_peer: self.selected_peer.as_deref(),
            manual_addr: &self.manual_addr,
            target_pin: &self.target_pin,
            show_manual: self.show_manual,
            show_recent: self.show_recent,
            recent: &self.recent,
        });
        emit(&PluginMessage::Ui { doc });
        self.emit_tray_with_peers(&peers, false);
    }

    fn emit_tray(&mut self, open_menu: bool) {
        let mut peers: Vec<Peer> = self.peers.values().cloned().collect();
        peers.sort_by(|a, b| a.alias.cmp(&b.alias));
        self.emit_tray_with_peers(&peers, open_menu);
    }

    fn emit_tray_with_peers(&mut self, peers: &[Peer], open_menu: bool) {
        let drop_enabled = self.settings.tray_enabled;
        let pending_drop = self.tray_pending.as_ref().map(|p| TrayPendingView {
            summary: &p.summary,
            total_bytes: p.total_bytes,
        });
        let items = build_tray_items(&TrayBuildInput {
            tray_enabled: drop_enabled,
            scanning: self.scanning,
            peers,
            favorites: &self.favorites,
            pending_drop,
            progress: self.active_progress.as_ref(),
            queue_len: self.queue.len(),
            has_received_folder: self.last_received_folder().is_some(),
        });
        let tray_key = (items.clone(), drop_enabled);
        if !open_menu && self.last_tray.as_ref() == Some(&tray_key) {
            return;
        }
        self.last_tray = Some(tray_key);
        emit(&PluginMessage::Tray {
            item: None,
            items,
            drop_enabled,
            open_menu,
        });
    }

    fn start_send_files(
        &mut self,
        peer: Peer,
        files: Vec<QueuedFile>,
        from_tray: bool,
        notify: bool,
    ) {
        if files.is_empty() || self.active_progress.is_some() {
            return;
        }
        let cancel = CancellationToken::new();
        self.send_cancel = Some(cancel.clone());
        self.active_send_session = None;
        self.remote_cancelled_session = None;
        self.transfer_started_at = None;
        self.send_from_tray = from_tray;
        self.notify_send_result = notify;
        self.active_progress = Some(ActiveProgress {
            label: format!("Sending to {}", peer.alias),
            detail: format!("{} file(s)", files.len()),
            fraction: 0.0,
            cancel_id: "cancel_transfer".into(),
        });
        let pin = (!self.target_pin.is_empty()).then(|| self.target_pin.clone());
        tokio::spawn(client::send_files(
            self.identity.clone(),
            self.shared.local_info(),
            peer,
            files,
            pin,
            cancel,
            self.send_tx.clone(),
        ));
    }

    async fn trigger_refresh_peers(&mut self) {
        if !self.server_listening {
            self.start_network().await;
        } else {
            self.rebind_multicast(false);
        }
        self.scan_seq = self.scan_seq.wrapping_add(1);
        self.scanning = true;
        spawn_announce_burst(
            self.multicast_sockets.clone(),
            self.shared.local_info(),
            self.settings.port,
            Some(self.scan_done_tx.clone()),
            self.scan_seq,
            self.multicast_cancel.clone(),
        );
        self.probe_favorites();
        // Also re-probe currently known peers reusing the shared unpinned HTTP client.
        let info = self.shared.local_info();
        for peer in self.peers.values().cloned() {
            let client = self.http_client.clone();
            let info = info.clone();
            let tx = self.peer_tx.clone();
            tokio::spawn(async move {
                if let Ok(fresh) =
                    probe_peer_with_client(&client, &info, peer.ip, peer.port, peer.protocol).await
                {
                    let _ = tx.send(fresh);
                }
            });
        }
        if self.server_listening {
            self.status_detail = "Scanning LAN...".into();
        }
    }

    async fn handle_host(&mut self, msg: HostMessage) {
        match msg {
            HostMessage::Init { .. } | HostMessage::Shutdown => {}
            HostMessage::Action { id } => self.handle_action(&id).await,
            HostMessage::Toggle { id, value } => self.handle_toggle(&id, value),
            HostMessage::Input { id, value } => self.handle_input(&id, value).await,
            HostMessage::Select { id, value } => {
                if id == "peer" {
                    self.had_peer_selection = true;
                    if self.selected_peer.as_deref() == Some(value.as_str()) {
                        self.selected_peer = None;
                    } else if self.peers.contains_key(&value) {
                        self.selected_peer = Some(value);
                    }
                }
            }
            HostMessage::Checklist { id, selected } => {
                if id == "incoming_files"
                    && let Some(offer) = &mut self.pending_offer
                {
                    offer.selected = selected.into_iter().collect();
                }
            }
            HostMessage::PickedPaths { id, paths } => {
                let pbufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
                if id == "save_dir" {
                    if let Some(first) = pbufs.first() {
                        self.settings.save_dir = first.to_string_lossy().into_owned();
                        self.sync_shared_settings();
                    }
                } else {
                    self.enqueue_paths(&pbufs);
                }
            }
            HostMessage::Drop { paths } => {
                self.subview = SubView::Transfer;
                let pbufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
                self.enqueue_paths(&pbufs);
            }
            HostMessage::Share { paths } => {
                self.subview = SubView::Transfer;
                let fresh_share = self
                    .last_share_at
                    .is_none_or(|t| t.elapsed() > Duration::from_secs(2));
                if fresh_share {
                    self.queue.clear();
                }
                self.last_share_at = Some(tokio::time::Instant::now());
                let pbufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
                self.enqueue_paths(&pbufs);
                self.had_peer_selection = true;
                self.selected_peer = None;
                if self.queue.is_empty() {
                    self.status_tone = Tone::Warn;
                    self.status_detail = "Selected folder contains no files".into();
                    self.set_notice(Tone::Warn, "Selected folder contains no files");
                } else {
                    let summary = summarize_drop(&pbufs, &self.queue);
                    self.trigger_refresh_peers().await;
                    self.set_notice(
                        Tone::Accent,
                        format!("Choose a device to send {summary} to"),
                    );
                }
            }
            HostMessage::TrayDrop { paths } => {
                if !self.settings.tray_enabled {
                    return;
                }
                let pbufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
                let mut collected = collect_paths(&pbufs);
                collected.truncate(MAX_QUEUE_FILES);
                if collected.is_empty() {
                    emit(&PluginMessage::Notify {
                        id: format!("tray-drop-empty-{}", Uuid::new_v4()),
                        title: "LocalSend".into(),
                        message: "Dropped folder contains no files".into(),
                        sound: false,
                        actions: Vec::new(),
                    });
                    return;
                }
                let total_bytes: u64 = collected.iter().map(|q| q.size).sum();
                let summary = summarize_drop(&pbufs, &collected);
                self.tray_pending = Some(TrayPendingSend {
                    summary,
                    files: collected,
                    total_bytes,
                });
                if self.peers.is_empty() {
                    self.trigger_refresh_peers().await;
                }
                self.emit_tray(true);
            }
            HostMessage::NotifyAction { id, action_id } => {
                if action_id == "open_folder"
                    && let Some(rid) = id.strip_prefix("received-")
                {
                    let folder = self
                        .recent
                        .iter()
                        .find_map(|r| match &r.kind {
                            RecentKind::SavedFolder(p) if r.id == rid => Some(p.clone()),
                            _ => None,
                        })
                        .unwrap_or_else(|| PathBuf::from(&self.settings.save_dir));
                    emit(&PluginMessage::OpenPath {
                        path: folder.to_string_lossy().into_owned(),
                    });
                } else if action_id == "default" || action_id == "action" {
                    self.subview = SubView::Transfer;
                } else if let Some(offer) = self.pending_offer.as_ref()
                    && offer.session_id == id
                {
                    match action_id.as_str() {
                        "accept" => self.resolve_offer(true, false),
                        "decline" => self.resolve_offer(false, false),
                        _ => {}
                    }
                }
            }
            HostMessage::ClipboardValue { req_id, text } => {
                if self
                    .pending_clipboard_req
                    .as_ref()
                    .is_some_and(|r| r.req_id == req_id)
                {
                    let req = self.pending_clipboard_req.take().unwrap();
                    if text.trim().is_empty() {
                        self.status_tone = Tone::Warn;
                        self.status_detail = "Clipboard is empty".into();
                        self.set_notice(Tone::Warn, "Clipboard is empty");
                        if req.from_tray {
                            emit(&PluginMessage::Notify {
                                id: format!("tray-clip-empty-{}", Uuid::new_v4()),
                                title: "LocalSend".into(),
                                message: "Clipboard is empty".into(),
                                sound: false,
                                actions: Vec::new(),
                            });
                        }
                    } else if let Some(peer) = req
                        .target_fp
                        .as_deref()
                        .and_then(|fp| self.peers.get(fp))
                        .cloned()
                        .or_else(|| self.selected_peer_obj())
                    {
                        self.notify_send_result = req.from_tray;
                        let id = self.identity.clone();
                        let info = self.shared.local_info();
                        let pin = (!self.target_pin.is_empty()).then(|| self.target_pin.clone());
                        let ptx = self.send_tx.clone();
                        tokio::spawn(async move {
                            let alias = peer.alias.clone();
                            match client::send_text(id, info, peer, text, pin).await {
                                Ok(()) => {
                                    let _ = ptx.send(SendProgress::Finished {
                                        count: 1,
                                        peer_alias: alias,
                                        is_clipboard: true,
                                    });
                                }
                                Err(err) => {
                                    let _ = ptx.send(SendProgress::Failed(format!("{err:#}")));
                                }
                            }
                        });
                        self.status_tone = Tone::Accent;
                        self.status_detail = "Sending clipboard text...".into();
                        self.set_notice(Tone::Accent, "Sending clipboard text...");
                    } else if req.from_tray {
                        emit(&PluginMessage::Notify {
                            id: format!("tray-clip-nopeer-{}", Uuid::new_v4()),
                            title: "LocalSend".into(),
                            message: "Selected device is no longer available".into(),
                            sound: false,
                            actions: Vec::new(),
                        });
                    }
                }
            }
            HostMessage::HaCommand { id, payload } => {
                let on = matches!(
                    payload.trim().to_ascii_uppercase().as_str(),
                    "ON" | "TRUE" | "1"
                );
                match id.as_str() {
                    "receive" => self.handle_toggle("receive_enabled", on),
                    "quick_save" => self.handle_toggle("quick_save", on),
                    _ => {}
                }
            }
        }
        self.emit_status_and_ui();
    }

    async fn handle_action(&mut self, id: &str) {
        match id {
            "view_transfer" => self.subview = SubView::Transfer,
            "view_settings" => self.subview = SubView::Settings,
            "toggle_manual" => self.show_manual = !self.show_manual,
            "toggle_recent" => self.show_recent = !self.show_recent,
            "refresh_peers" | "tray_refresh" => {
                self.trigger_refresh_peers().await;
            }
            "tray_drop_cancel" => {
                self.tray_pending = None;
            }
            _ if id.starts_with("tray_drop_send:") => {
                let fp = &id["tray_drop_send:".len()..];
                if let Some(peer) = self.peers.get(fp).cloned()
                    && self.active_progress.is_none()
                    && let Some(pending) = self.tray_pending.take()
                {
                    self.start_send_files(peer, pending.files, true, true);
                }
            }
            _ if id.starts_with("tray_queue_send:") => {
                let fp = &id["tray_queue_send:".len()..];
                if let Some(peer) = self.peers.get(fp).cloned()
                    && !self.queue.is_empty()
                {
                    let files = self.queue.clone();
                    self.start_send_files(peer, files, false, true);
                }
            }
            _ if id.starts_with("tray_clip:") => {
                let fp = &id["tray_clip:".len()..];
                if self.peers.contains_key(fp) {
                    let req_id = Uuid::new_v4().to_string();
                    self.pending_clipboard_req = Some(PendingClipboardReq {
                        req_id: req_id.clone(),
                        target_fp: Some(fp.to_owned()),
                        from_tray: true,
                    });
                    emit(&PluginMessage::ClipboardGet { req_id });
                }
            }
            "accept_incoming" => self.resolve_offer(true, false),
            "accept_and_copy_incoming" => self.resolve_offer(true, true),
            "decline_incoming" => self.resolve_offer(false, false),
            "cancel_transfer" => {
                if let Some(cancel) = self.send_cancel.take() {
                    cancel.cancel();
                }
                self.active_send_session = None;
                self.remote_cancelled_session = None;
                self.shared.cancel_active().await;
                self.active_progress = None;
                self.transfer_started_at = None;
                self.status_tone = Tone::Warn;
                self.status_detail = "Transfer cancelled".into();
                self.set_notice(Tone::Warn, "Transfer cancelled");
            }
            "dismiss_notice" => {
                self.clear_notice();
            }
            "clear_queue" => {
                self.queue.clear();
                if self.queue.capacity() > 64 {
                    self.queue.shrink_to_fit();
                }
                self.sync_web_files();
            }
            _ if id.starts_with("remove_queue:") => {
                let qid = &id["remove_queue:".len()..];
                self.queue.retain(|q| q.id != qid);
                self.sync_web_files();
            }
            "copy_latest_clipboard" => {
                if let Some((_, text, _)) = self.latest_clipboard.take() {
                    emit(&PluginMessage::ClipboardSet { text });
                    self.status_tone = Tone::Ok;
                    self.status_detail = "Copied received text to clipboard".into();
                    self.set_notice(Tone::Ok, "Copied received text to clipboard");
                }
            }
            "dismiss_latest_clipboard" => {
                self.latest_clipboard = None;
            }
            "open_latest_received" => {
                if let Some((_, folder, _)) = self.latest_received.take() {
                    emit(&PluginMessage::OpenPath {
                        path: folder.to_string_lossy().into_owned(),
                    });
                }
            }
            "dismiss_latest_received" => {
                self.latest_received = None;
            }
            "tray_open_folder" => {
                let folder = self
                    .last_received_folder()
                    .cloned()
                    .unwrap_or_else(|| PathBuf::from(&self.settings.save_dir));
                emit(&PluginMessage::OpenPath {
                    path: folder.to_string_lossy().into_owned(),
                });
            }
            "send_clipboard" => {
                let req_id = Uuid::new_v4().to_string();
                self.pending_clipboard_req = Some(PendingClipboardReq {
                    req_id: req_id.clone(),
                    target_fp: None,
                    from_tray: false,
                });
                emit(&PluginMessage::ClipboardGet { req_id });
            }
            "send_selected" => {
                if let Some(peer) = self.selected_peer_obj()
                    && !self.queue.is_empty()
                {
                    let files = self.queue.clone();
                    self.start_send_files(peer, files, false, false);
                }
            }
            _ if id.starts_with("send_to:") => {
                let fp = &id["send_to:".len()..];
                if let Some(peer) = self.peers.get(fp).cloned()
                    && !self.queue.is_empty()
                    && self.active_progress.is_none()
                {
                    self.had_peer_selection = true;
                    self.selected_peer = Some(fp.to_owned());
                    let files = self.queue.clone();
                    self.start_send_files(peer, files, false, false);
                }
            }
            _ if id.starts_with("fav_toggle:") => {
                let fp = &id["fav_toggle:".len()..];
                if let Some(pos) = self.favorites.iter().position(|f| f.fingerprint == fp) {
                    self.favorites.remove(pos);
                } else if let Some(peer) = self.peers.get(fp) {
                    self.favorites.push(FavoritePeer {
                        fingerprint: peer.fingerprint.clone(),
                        alias: peer.alias.clone(),
                        ip: peer.ip.to_string(),
                        port: peer.port,
                    });
                }
                let _ = save_favorites(&self.data_dir, &self.favorites);
            }
            _ if id.starts_with("fav_remove:") => {
                let fp = &id["fav_remove:".len()..];
                self.favorites.retain(|f| f.fingerprint != fp);
                let _ = save_favorites(&self.data_dir, &self.favorites);
            }
            _ if id.starts_with("recent_open:") => {
                let rid = &id["recent_open:".len()..];
                if let Some(RecentKind::SavedFolder(p)) =
                    self.recent.iter().find(|r| r.id == rid).map(|r| &r.kind)
                {
                    emit(&PluginMessage::OpenPath {
                        path: p.to_string_lossy().into_owned(),
                    });
                }
            }
            _ if id.starts_with("recent_copy:") => {
                let rid = &id["recent_copy:".len()..];
                if let Some(RecentKind::ReceivedText(text)) =
                    self.recent.iter().find(|r| r.id == rid).map(|r| &r.kind)
                {
                    emit(&PluginMessage::ClipboardSet { text: text.clone() });
                    self.status_detail = "Copied received text to clipboard".into();
                    self.set_notice(Tone::Ok, "Copied received text to clipboard");
                }
            }
            _ => {}
        }
    }

    fn handle_toggle(&mut self, id: &str, value: bool) {
        match id {
            "receive_enabled" => {
                self.settings.receive_enabled = value;
                self.sync_shared_settings();
                if self.settings.ha_expose_receive {
                    emit(&PluginMessage::HaState {
                        id: "receive".into(),
                        state: on_off(value).into(),
                    });
                }
            }
            "quick_save" => {
                self.settings.quick_save = value;
                self.sync_shared_settings();
                if self.settings.ha_expose_quick_save {
                    emit(&PluginMessage::HaState {
                        id: "quick_save".into(),
                        state: on_off(value).into(),
                    });
                }
            }
            "verify_checksums" => {
                self.settings.verify_checksums = value;
                self.sync_shared_settings();
            }
            "web_share" => {
                self.settings.web_share = value;
                self.sync_shared_settings();
                self.sync_web_files();
            }
            "clear_queue_after_send" => {
                self.settings.clear_queue_after_send = value;
                self.sync_shared_settings();
            }
            "tray_enabled" => {
                self.settings.tray_enabled = value;
                if !value {
                    self.tray_pending = None;
                }
                self.sync_shared_settings();
            }
            "ha_expose_plugin_switch" => {
                self.settings.ha_expose_plugin_switch = value;
                self.sync_shared_settings();
                self.register_ha();
            }
            "ha_expose_receive" => {
                self.settings.ha_expose_receive = value;
                self.sync_shared_settings();
                self.register_ha();
            }
            "ha_expose_quick_save" => {
                self.settings.ha_expose_quick_save = value;
                self.sync_shared_settings();
                self.register_ha();
            }
            _ => {}
        }
    }

    async fn handle_input(&mut self, id: &str, value: String) {
        let trimmed = value.trim().to_owned();
        match id {
            "alias" if !trimmed.is_empty() => {
                self.settings.alias = trimmed;
                self.sync_shared_settings();
            }
            "pin" => {
                self.settings.pin = trimmed;
                self.sync_shared_settings();
                self.shared.clear_pin_attempts().await;
            }
            "target_pin" => {
                self.target_pin = trimmed;
            }
            "port" => {
                if let Ok(port) = trimmed.parse::<u16>()
                    && port >= 1024
                    && port != self.settings.port
                {
                    self.settings.port = port;
                    self.sync_shared_settings();
                    self.start_network().await;
                }
            }
            "manual_addr" if !trimmed.is_empty() => {
                self.manual_addr = trimmed.clone();
                let (ip_str, port) = match trimmed.rsplit_once(':') {
                    Some((h, p)) if !h.contains(':') => {
                        (h, p.parse::<u16>().unwrap_or(protocol::DEFAULT_PORT))
                    }
                    _ => (trimmed.as_str(), protocol::DEFAULT_PORT),
                };
                if let Ok(ip) = ip_str.parse::<IpAddr>() {
                    let client = self.http_client.clone();
                    let info = self.shared.local_info();
                    let tx = self.peer_tx.clone();
                    self.status_detail = format!("Probing {ip}:{port}...");
                    self.set_notice(Tone::Accent, format!("Probing {ip}:{port}..."));
                    tokio::spawn(async move {
                        if let Ok(peer) =
                            probe_peer_with_client(&client, &info, ip, port, ProtocolType::Https)
                                .await
                        {
                            let _ = tx.send(peer);
                        } else if let Ok(peer) =
                            probe_peer_with_client(&client, &info, ip, port, ProtocolType::Http)
                                .await
                        {
                            let _ = tx.send(peer);
                        }
                    });
                } else {
                    self.status_tone = Tone::Warn;
                    self.status_detail = "Enter a valid IP address (e.g. 192.168.1.42)".into();
                    self.set_notice(Tone::Warn, "Enter a valid IP address (e.g. 192.168.1.42)");
                }
            }
            _ => {}
        }
    }

    fn enqueue_paths(&mut self, paths: &[PathBuf]) {
        let collected = collect_paths(paths);
        if !collected.is_empty() {
            let mut existing: HashSet<PathBuf> =
                self.queue.iter().map(|q| q.path.clone()).collect();
            for item in collected {
                if self.queue.len() >= MAX_QUEUE_FILES {
                    break;
                }
                if existing.insert(item.path.clone()) {
                    self.queue.push(item);
                }
            }
            self.sync_web_files();
            self.status_tone = Tone::Ok;
            self.status_detail = format!("{} file(s) ready to send", self.queue.len());
        }
    }

    fn resolve_offer(&mut self, accept: bool, auto_copy: bool) {
        if let Some(mut offer) = self.pending_offer.take()
            && let Some(tx) = offer.decision_tx.take()
        {
            if accept {
                self.auto_copy_next_text = auto_copy;
                let _ = tx.send(PrepareDecision::Accept(offer.selected));
                self.status_tone = Tone::Accent;
                self.status_detail = format!("Receiving from {}...", offer.sender_alias);
            } else {
                self.auto_copy_next_text = false;
                let _ = tx.send(PrepareDecision::Decline);
                self.status_tone = Tone::Neutral;
                self.status_detail = format!("Declined transfer from {}", offer.sender_alias);
            }
        }
    }

    fn handle_server_event(&mut self, ev: ServerEvent) {
        match ev {
            ServerEvent::PeerRegistered(peer) => self.upsert_peer(peer),
            ServerEvent::IncomingOffer {
                session_id,
                sender_alias,
                sender_ip,
                files,
                decision_tx,
            } => {
                let selected: HashSet<String> = files.iter().map(|f| f.id.clone()).collect();
                let single_text = (files.len() == 1)
                    .then(|| files.first())
                    .flatten()
                    .filter(|f| is_text_message(f))
                    .and_then(|f| f.preview.as_deref());
                let (title, msg) = if let Some(prev) = single_text {
                    (
                        format!("Text from {sender_alias}"),
                        single_line_preview(prev, 120),
                    )
                } else {
                    let total_bytes: u64 = files.iter().map(|f| f.size).sum();
                    (
                        format!("Incoming from {sender_alias}"),
                        format!("{} file(s) ({})", files.len(), human_bytes(total_bytes)),
                    )
                };
                emit(&PluginMessage::Notify {
                    id: session_id.clone(),
                    title,
                    message: msg,
                    sound: true,
                    actions: vec![
                        NotifyAction {
                            id: "accept".into(),
                            title: "Accept".into(),
                        },
                        NotifyAction {
                            id: "decline".into(),
                            title: "Decline".into(),
                        },
                    ],
                });
                self.pending_offer = Some(PendingOffer {
                    session_id,
                    sender_alias,
                    sender_ip,
                    files,
                    selected,
                    decision_tx: Some(decision_tx),
                });
            }
            ServerEvent::OfferExpired { session_id } => {
                if self
                    .pending_offer
                    .as_ref()
                    .is_some_and(|o| o.session_id == session_id)
                {
                    self.pending_offer = None;
                    self.status_tone = Tone::Neutral;
                    self.status_detail = "Incoming transfer timed out".into();
                }
            }
            ServerEvent::ReceiveProgress {
                file_name,
                received_bytes,
                total_bytes,
                ..
            } => {
                let started = *self
                    .transfer_started_at
                    .get_or_insert_with(std::time::Instant::now);
                let frac = if total_bytes > 0 {
                    (received_bytes as f32 / total_bytes as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                self.active_progress = Some(ActiveProgress {
                    label: format!("Receiving {file_name}"),
                    detail: format_transfer_detail(received_bytes, total_bytes, started.elapsed()),
                    fraction: frac,
                    cancel_id: "cancel_transfer".into(),
                });
            }
            ServerEvent::ReceiveFinished {
                saved_paths,
                received_texts,
                sender_alias,
                ..
            } => {
                self.active_progress = None;
                self.transfer_started_at = None;
                self.status_tone = Tone::Ok;
                let copy_now = std::mem::take(&mut self.auto_copy_next_text);
                for text in received_texts {
                    if copy_now {
                        emit(&PluginMessage::ClipboardSet { text: text.clone() });
                    }
                    self.set_latest_clipboard(sender_alias.clone(), text.clone());
                    let preview: String = text.chars().take(60).collect();
                    self.push_recent(RecentItem {
                        id: Uuid::new_v4().to_string(),
                        title: format!("Text from {sender_alias}"),
                        subtitle: preview,
                        kind: RecentKind::ReceivedText(text),
                    });
                }
                if !saved_paths.is_empty() {
                    let save_root = PathBuf::from(&self.settings.save_dir);
                    let folder = received_open_folder(&save_root, &saved_paths);
                    let recent_id = Uuid::new_v4().to_string();
                    let count = saved_paths.len();
                    let summary = if count == 1 {
                        format!("Received 1 file from {sender_alias}")
                    } else {
                        format!("Received {count} files from {sender_alias}")
                    };
                    self.status_detail = summary.clone();
                    self.latest_received = Some((
                        summary,
                        folder.clone(),
                        tokio::time::Instant::now() + RECEIVED_BANNER_TTL,
                    ));
                    let folder_name = folder
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&self.settings.save_dir);
                    emit(&PluginMessage::Notify {
                        id: format!("received-{recent_id}"),
                        title: format!("Received from {sender_alias}"),
                        message: if count == 1 {
                            format!("1 file saved to {folder_name}")
                        } else {
                            format!("{count} files saved to {folder_name}")
                        },
                        sound: false,
                        actions: vec![NotifyAction {
                            id: "open_folder".into(),
                            title: "Open Folder".into(),
                        }],
                    });
                    self.push_recent(RecentItem {
                        id: recent_id,
                        title: format!("{count} file(s) from {sender_alias}"),
                        subtitle: folder.to_string_lossy().into_owned(),
                        kind: RecentKind::SavedFolder(folder),
                    });
                } else {
                    self.status_detail = format!("Received message from {sender_alias}");
                }
            }
            ServerEvent::ReceiveFailed { reason, .. } => {
                self.active_progress = None;
                self.transfer_started_at = None;
                self.status_tone = Tone::Error;
                self.status_detail = reason.clone();
                self.set_notice(Tone::Error, reason);
            }
            ServerEvent::RemoteSendCancelled {
                peer_ip,
                session_id,
            } => {
                if let Some((target_ip, active_sid)) = &self.active_send_session
                    && *target_ip == peer_ip
                    && *active_sid == session_id
                {
                    self.remote_cancelled_session = Some(session_id);
                    if let Some(cancel) = self.send_cancel.take() {
                        cancel.cancel();
                    }
                    self.active_send_session = None;
                    self.active_progress = None;
                    self.transfer_started_at = None;
                    self.status_tone = Tone::Warn;
                    self.status_detail = "Transfer cancelled by receiver".into();
                    self.set_notice(Tone::Warn, "Transfer cancelled by receiver");
                }
            }
            ServerEvent::ListenerFailed { error } => {
                self.server_listening = false;
                self.status_tone = Tone::Error;
                self.status_title = format!("Port {} listener stopped", self.settings.port);
                self.status_detail = error;
            }
        }
    }

    fn handle_send_progress(&mut self, prog: SendProgress) {
        match prog {
            SendProgress::Started {
                peer_ip,
                session_id,
            } => {
                self.active_send_session = Some((peer_ip, session_id));
                self.transfer_started_at = Some(std::time::Instant::now());
            }
            SendProgress::Transferring {
                file_name,
                sent_bytes,
                total_bytes,
            } => {
                let started = *self
                    .transfer_started_at
                    .get_or_insert_with(std::time::Instant::now);
                let frac = if total_bytes > 0 {
                    (sent_bytes as f32 / total_bytes as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                self.active_progress = Some(ActiveProgress {
                    label: format!("Sending {file_name}"),
                    detail: format_transfer_detail(sent_bytes, total_bytes, started.elapsed()),
                    fraction: frac,
                    cancel_id: "cancel_transfer".into(),
                });
            }
            SendProgress::Finished {
                count,
                peer_alias,
                is_clipboard,
            } => {
                self.active_progress = None;
                self.transfer_started_at = None;
                self.send_cancel = None;
                let was_cancelled =
                    self.active_send_session.take().is_some_and(|(_, sid)| {
                        self.remote_cancelled_session.as_deref() == Some(&sid)
                    }) || self.remote_cancelled_session.is_some();
                self.remote_cancelled_session = None;
                let was_tray_drop = std::mem::take(&mut self.send_from_tray);
                let notify_result = std::mem::take(&mut self.notify_send_result);
                if was_cancelled {
                    self.status_tone = Tone::Warn;
                    self.status_detail = format!("Transfer cancelled by {peer_alias}");
                    self.set_notice(Tone::Warn, self.status_detail.clone());
                    if notify_result {
                        emit(&PluginMessage::Notify {
                            id: format!("tray-send-{}", Uuid::new_v4()),
                            title: "LocalSend".into(),
                            message: self.status_detail.clone(),
                            sound: false,
                            actions: Vec::new(),
                        });
                    }
                    return;
                }
                if !is_clipboard && !was_tray_drop && self.settings.clear_queue_after_send {
                    self.queue.clear();
                    if self.queue.capacity() > 64 {
                        self.queue.shrink_to_fit();
                    }
                    self.sync_web_files();
                }
                self.status_tone = Tone::Ok;
                self.status_detail = if is_clipboard {
                    format!("Sent clipboard text to {peer_alias}")
                } else {
                    format!("Sent {count} item(s) to {peer_alias}")
                };
                self.set_notice(Tone::Ok, self.status_detail.clone());
                if notify_result {
                    emit(&PluginMessage::Notify {
                        id: format!("tray-send-{}", Uuid::new_v4()),
                        title: "LocalSend".into(),
                        message: self.status_detail.clone(),
                        sound: false,
                        actions: Vec::new(),
                    });
                }
                self.push_recent(RecentItem {
                    id: Uuid::new_v4().to_string(),
                    title: self.status_detail.clone(),
                    subtitle: "Completed".into(),
                    kind: RecentKind::SentInfo,
                });
            }
            SendProgress::Failed(reason) => {
                self.active_progress = None;
                self.transfer_started_at = None;
                self.send_cancel = None;
                self.active_send_session = None;
                self.send_from_tray = false;
                let notify_result = std::mem::take(&mut self.notify_send_result);
                let was_remote = self.remote_cancelled_session.take().is_some();
                self.status_tone = if was_remote { Tone::Warn } else { Tone::Error };
                self.status_detail = if was_remote {
                    "Transfer cancelled by receiver".into()
                } else {
                    reason
                };
                self.set_notice(self.status_tone, self.status_detail.clone());
                if notify_result {
                    emit(&PluginMessage::Notify {
                        id: format!("tray-send-err-{}", Uuid::new_v4()),
                        title: "LocalSend".into(),
                        message: self.status_detail.clone(),
                        sound: false,
                        actions: Vec::new(),
                    });
                }
            }
        }
    }

    fn set_notice(&mut self, tone: Tone, message: impl Into<String>) {
        let ttl = if tone == Tone::Error {
            ERROR_NOTICE_TTL
        } else {
            NOTICE_TTL
        };
        self.notice = Some((tone, message.into(), tokio::time::Instant::now() + ttl));
    }

    fn clear_notice(&mut self) {
        self.notice = None;
        if self.server_listening && self.active_progress.is_none() {
            self.status_tone = Tone::Ok;
        }
    }

    fn set_latest_clipboard(&mut self, sender: String, text: String) {
        self.latest_clipboard = Some((
            sender,
            text,
            tokio::time::Instant::now() + CLIPBOARD_BANNER_TTL,
        ));
    }

    fn next_banner_expiry(&self) -> Option<tokio::time::Instant> {
        [
            self.notice.as_ref().map(|(_, _, exp)| *exp),
            self.latest_clipboard.as_ref().map(|(_, _, exp)| *exp),
            self.latest_received.as_ref().map(|(_, _, exp)| *exp),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn expire_banners(&mut self, now: tokio::time::Instant) -> bool {
        let mut changed = false;
        if self.notice.as_ref().is_some_and(|(_, _, exp)| now >= *exp) {
            self.clear_notice();
            changed = true;
        }
        if self
            .latest_clipboard
            .as_ref()
            .is_some_and(|(_, _, exp)| now >= *exp)
        {
            self.latest_clipboard = None;
            changed = true;
        }
        if self
            .latest_received
            .as_ref()
            .is_some_and(|(_, _, exp)| now >= *exp)
        {
            self.latest_received = None;
            changed = true;
        }
        changed
    }

    fn last_received_folder(&self) -> Option<&PathBuf> {
        self.recent.iter().find_map(|r| match &r.kind {
            RecentKind::SavedFolder(p) => Some(p),
            _ => None,
        })
    }

    fn push_recent(&mut self, item: RecentItem) {
        self.recent.insert(0, item);
        self.recent.truncate(8);
    }

    fn selected_peer_obj(&self) -> Option<Peer> {
        self.selected_peer
            .as_deref()
            .and_then(|fp| self.peers.get(fp))
            .cloned()
    }
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

fn summarize_drop(raw_paths: &[PathBuf], files: &[QueuedFile]) -> String {
    if raw_paths.len() == 1 {
        let p = &raw_paths[0];
        let name = p
            .file_name()
            .map(|n| single_line_preview(&n.to_string_lossy(), 28))
            .unwrap_or_else(|| "item".into());
        if p.is_dir() {
            let n = files.len();
            let noun = if n == 1 { "file" } else { "files" };
            return format!("\"{name}\" ({n} {noun})");
        }
        return format!("\"{name}\"");
    }
    let n = files.len();
    let noun = if n == 1 { "file" } else { "files" };
    format!("{n} {noun}")
}

/// Choose the folder to open for a completed receive batch: if every saved file landed
/// inside the same top-level subfolder of `save_root` (a folder transfer), open that
/// subfolder; otherwise open `save_root`.
fn received_open_folder(save_root: &std::path::Path, saved_paths: &[PathBuf]) -> PathBuf {
    let mut top: Option<std::ffi::OsString> = None;
    for path in saved_paths {
        let Ok(rel) = path.strip_prefix(save_root) else {
            return save_root.to_path_buf();
        };
        let mut comps = rel.components();
        let (Some(std::path::Component::Normal(first)), Some(_)) = (comps.next(), comps.next())
        else {
            return save_root.to_path_buf();
        };
        match &top {
            None => top = Some(first.to_os_string()),
            Some(existing) if existing == first => {}
            Some(_) => return save_root.to_path_buf(),
        }
    }
    match top {
        Some(dir) => save_root.join(dir),
        None => save_root.to_path_buf(),
    }
}

fn build_ha_entities(settings: &Settings) -> Vec<HaEntitySpec> {
    let mut entities = Vec::new();
    if settings.ha_expose_receive {
        entities.push(HaEntitySpec {
            id: "receive".into(),
            kind: HaEntityKind::Switch,
            name: "LocalSend Receive".into(),
            icon: Some("mdi:file-download".into()),
            state: Some(on_off(settings.receive_enabled).into()),
        });
    }
    if settings.ha_expose_quick_save {
        entities.push(HaEntitySpec {
            id: "quick_save".into(),
            kind: HaEntityKind::Switch,
            name: "LocalSend Quick Save".into(),
            icon: Some("mdi:flash".into()),
            state: Some(on_off(settings.quick_save).into()),
        });
    }
    entities
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{PrepareUploadRequest, PrepareUploadResponse};
    use sha2::{Digest, Sha256};

    #[tokio::test]
    async fn loopback_prepare_subset_upload_sha256_and_cancel() {
        identity::ensure_crypto_provider();
        let dir = std::env::temp_dir().join(format!(
            "hexa-ls-e2e-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let save_dir = dir.join("saved");
        std::fs::create_dir_all(&save_dir).unwrap();

        let srv_id = Identity::load_or_generate(&dir.join("srv")).unwrap();
        let cli_id = Identity::load_or_generate(&dir.join("cli")).unwrap();
        let settings = Settings {
            receive_enabled: true,
            alias: "Receiver".into(),
            port: 0,
            save_dir: save_dir.to_string_lossy().into_owned(),
            quick_save: false,
            pin: "4321".into(),
            web_share: false,
            verify_checksums: true,
            clear_queue_after_send: true,
            ..Settings::default()
        };
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let shared = ServerShared::new(srv_id.clone(), settings, ev_tx);
        let cancel = CancellationToken::new();
        let addr = spawn_https_server(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            Arc::clone(&shared),
            cancel.clone(),
        )
        .await
        .unwrap();

        // Spawn approval handler that accepts ONLY f1 (subset filtering!).
        let approve_task = tokio::spawn(async move {
            let mut finished_paths = Vec::new();
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    ServerEvent::IncomingOffer { decision_tx, .. } => {
                        let mut accept = HashSet::new();
                        accept.insert("f1".into());
                        let _ = decision_tx.send(PrepareDecision::Accept(accept));
                    }
                    ServerEvent::ReceiveFinished { saved_paths, .. } => {
                        finished_paths = saved_paths;
                        break;
                    }
                    _ => {}
                }
            }
            finished_paths
        });

        let payload = b"hello local send streaming sha256 check!";
        let sha: String = Sha256::digest(payload)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();

        let client =
            discovery::build_http_client(&cli_id, Some(srv_id.fingerprint.clone())).unwrap();
        let base = format!("https://127.0.0.1:{}", addr.port());

        let prep_req = PrepareUploadRequest {
            info: protocol::RegisterDto {
                alias: "Sender".into(),
                version: protocol::LOCALSEND_VERSION.into(),
                device_model: Some("Test".into()),
                device_type: Some(protocol::DeviceType::Desktop),
                fingerprint: cli_id.fingerprint.clone(),
                port: 53317,
                protocol: ProtocolType::Https,
                download: false,
            },
            files: HashMap::from([
                (
                    "f1".into(),
                    FileDto {
                        id: "f1".into(),
                        file_name: "../evil/hello.txt".into(),
                        size: payload.len() as u64,
                        file_type: "text/plain".into(),
                        sha256: Some(sha),
                        preview: None,
                        metadata: None,
                    },
                ),
                (
                    "f2".into(),
                    FileDto {
                        id: "f2".into(),
                        file_name: "skipped.bin".into(),
                        size: 10,
                        file_type: "application/octet-stream".into(),
                        sha256: None,
                        preview: None,
                        metadata: None,
                    },
                ),
            ]),
        };

        // Wrong PIN -> 401
        let bad_pin = client
            .post(format!("{base}/api/localsend/v2/prepare-upload?pin=0000"))
            .json(&prep_req)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_pin.status().as_u16(), 401);

        // Correct PIN -> 200 with ONLY f1 token (f2 filtered out)
        let ok_resp = client
            .post(format!("{base}/api/localsend/v2/prepare-upload?pin=4321"))
            .json(&prep_req)
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status().as_u16(), 200);
        let prep: PrepareUploadResponse = ok_resp.json().await.unwrap();
        assert_eq!(prep.files.len(), 1);
        let token = prep.files.get("f1").unwrap();

        // Stream upload f1
        let up = client
            .post(format!(
                "{base}/api/localsend/v2/upload?sessionId={}&fileId=f1&token={token}",
                prep.session_id
            ))
            .body(payload.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(up.status().as_u16(), 200);

        let saved = approve_task.await.unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].file_name().unwrap(), "hello.txt");
        assert_eq!(std::fs::read(&saved[0]).unwrap(), payload);

        // Verify cancel endpoint returns 200 cleanly
        let cancel_resp = client
            .post(format!(
                "{base}/api/localsend/v2/cancel?sessionId={}",
                prep.session_id
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(cancel_resp.status().as_u16(), 200);

        cancel.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn text_message_file_type_text_received_in_memory_not_as_file() {
        identity::ensure_crypto_provider();
        let dir = std::env::temp_dir().join(format!(
            "hexa-ls-txt-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let save_dir = dir.join("saved");
        std::fs::create_dir_all(&save_dir).unwrap();

        let srv_id = Identity::load_or_generate(&dir.join("srv")).unwrap();
        let cli_id = Identity::load_or_generate(&dir.join("cli")).unwrap();
        let settings = Settings {
            receive_enabled: true,
            alias: "Receiver".into(),
            port: 0,
            save_dir: save_dir.to_string_lossy().into_owned(),
            quick_save: true,
            pin: String::new(),
            web_share: false,
            verify_checksums: true,
            clear_queue_after_send: true,
            ..Settings::default()
        };
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let shared = ServerShared::new(srv_id.clone(), settings, ev_tx);
        let cancel = CancellationToken::new();
        let addr = spawn_https_server(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            Arc::clone(&shared),
            cancel.clone(),
        )
        .await
        .unwrap();

        let client =
            discovery::build_http_client(&cli_id, Some(srv_id.fingerprint.clone())).unwrap();
        let req = PrepareUploadRequest {
            info: protocol::RegisterDto {
                alias: "Phone".into(),
                version: protocol::LOCALSEND_VERSION.into(),
                device_model: Some("iOS".into()),
                device_type: Some(protocol::DeviceType::Mobile),
                fingerprint: cli_id.fingerprint.clone(),
                port: 53317,
                protocol: ProtocolType::Https,
                download: false,
            },
            files: HashMap::from([(
                "t1".into(),
                FileDto {
                    id: "t1".into(),
                    file_name: "abc.txt".into(),
                    size: 16,
                    file_type: "text".into(),
                    sha256: None,
                    preview: Some("hello from phone".into()),
                    metadata: None,
                },
            )]),
        };
        let resp = client
            .post(format!(
                "https://127.0.0.1:{}/api/localsend/v2/prepare-upload",
                addr.port()
            ))
            .json(&req)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 204);

        let ev = ev_rx.recv().await.unwrap();
        match ev {
            ServerEvent::ReceiveFinished {
                saved_paths,
                received_texts,
                ..
            } => {
                assert!(saved_paths.is_empty());
                assert_eq!(received_texts, vec!["hello from phone".to_string()]);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(std::fs::read_dir(&save_dir).unwrap().count(), 0);
        cancel.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ha_entity_toggles_filter_localsend_entities() {
        let mut settings = Settings::default();
        assert_eq!(build_ha_entities(&settings).len(), 2);
        settings.ha_expose_receive = false;
        let ids: Vec<String> = build_ha_entities(&settings)
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec!["quick_save"]);
        settings.ha_expose_quick_save = false;
        assert!(build_ha_entities(&settings).is_empty());
    }

    #[tokio::test]
    async fn folder_transfer_preserves_structure_and_rejects_truncated_upload() {
        identity::ensure_crypto_provider();
        let dir = std::env::temp_dir().join(format!(
            "hexa-ls-folder-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let save_dir = dir.join("saved");
        std::fs::create_dir_all(&save_dir).unwrap();

        let srv_id = Identity::load_or_generate(&dir.join("srv")).unwrap();
        let cli_id = Identity::load_or_generate(&dir.join("cli")).unwrap();
        let settings = Settings {
            receive_enabled: true,
            alias: "Receiver".into(),
            port: 0,
            save_dir: save_dir.to_string_lossy().into_owned(),
            quick_save: true,
            pin: String::new(),
            web_share: false,
            verify_checksums: true,
            clear_queue_after_send: true,
            ..Settings::default()
        };
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let shared = ServerShared::new(srv_id.clone(), settings, ev_tx);
        let cancel = CancellationToken::new();
        let addr = spawn_https_server(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            Arc::clone(&shared),
            cancel.clone(),
        )
        .await
        .unwrap();

        let client =
            discovery::build_http_client(&cli_id, Some(srv_id.fingerprint.clone())).unwrap();
        let base = format!("https://127.0.0.1:{}", addr.port());

        // 1. Folder transfer preserves Vacation/notes.txt and Vacation/Day1/pic.jpg.
        let prep_req = PrepareUploadRequest {
            info: protocol::RegisterDto {
                alias: "Sender".into(),
                version: protocol::LOCALSEND_VERSION.into(),
                device_model: Some("Test".into()),
                device_type: Some(protocol::DeviceType::Desktop),
                fingerprint: cli_id.fingerprint.clone(),
                port: 53317,
                protocol: ProtocolType::Https,
                download: false,
            },
            files: HashMap::from([
                (
                    "f1".into(),
                    FileDto {
                        id: "f1".into(),
                        file_name: "Vacation/notes.txt".into(),
                        size: 5,
                        file_type: "text/plain".into(),
                        sha256: None,
                        preview: None,
                        metadata: None,
                    },
                ),
                (
                    "f2".into(),
                    FileDto {
                        id: "f2".into(),
                        file_name: "Vacation/Day1/pic.jpg".into(),
                        size: 4,
                        file_type: "image/jpeg".into(),
                        sha256: None,
                        preview: None,
                        metadata: None,
                    },
                ),
            ]),
        };

        let prep: PrepareUploadResponse = client
            .post(format!("{base}/api/localsend/v2/prepare-upload"))
            .json(&prep_req)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(prep.files.len(), 2);

        let up1 = client
            .post(format!(
                "{base}/api/localsend/v2/upload?sessionId={}&fileId=f1&token={}",
                prep.session_id, prep.files["f1"]
            ))
            .body(b"hello".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(up1.status().as_u16(), 200);

        let up2 = client
            .post(format!(
                "{base}/api/localsend/v2/upload?sessionId={}&fileId=f2&token={}",
                prep.session_id, prep.files["f2"]
            ))
            .body(b"jpeg".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(up2.status().as_u16(), 200);

        let mut saved_paths = Vec::new();
        while let Some(ev) = ev_rx.recv().await {
            if let ServerEvent::ReceiveFinished { saved_paths: p, .. } = ev {
                saved_paths = p;
                break;
            }
        }
        assert_eq!(saved_paths.len(), 2);
        assert_eq!(
            std::fs::read(save_dir.join("Vacation/notes.txt")).unwrap(),
            b"hello"
        );
        assert_eq!(
            std::fs::read(save_dir.join("Vacation/Day1/pic.jpg")).unwrap(),
            b"jpeg"
        );
        assert_eq!(
            received_open_folder(&save_dir, &saved_paths),
            save_dir.join("Vacation")
        );

        // 2. Truncated upload (declares 10 bytes, sends 3) is rejected with 400.
        let trunc_req = PrepareUploadRequest {
            info: prep_req.info,
            files: HashMap::from([(
                "t1".into(),
                FileDto {
                    id: "t1".into(),
                    file_name: "short.bin".into(),
                    size: 10,
                    file_type: "application/octet-stream".into(),
                    sha256: None,
                    preview: None,
                    metadata: None,
                },
            )]),
        };
        let prep2: PrepareUploadResponse = client
            .post(format!("{base}/api/localsend/v2/prepare-upload"))
            .json(&trunc_req)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let bad = client
            .post(format!(
                "{base}/api/localsend/v2/upload?sessionId={}&fileId=t1&token={}",
                prep2.session_id, prep2.files["t1"]
            ))
            .body(b"abc".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status().as_u16(), 400);
        assert!(!save_dir.join("short.bin").exists());

        cancel.cancel();
        let _ = std::fs::remove_dir_all(dir);
    }
}
