//! Hexa-KVM — LAN software KVM (shared mouse, keyboard & clipboard) sidecar plugin for HexaAgent.
//! Inspired by `feschber/lan-mouse`.
mod config;
mod discovery;
mod keymap;
mod net;
mod platform;
mod protocol;
mod ui;
mod wire;

use anyhow::Result;
use config::{
    ClipboardMode, DeviceRole, KvmConfig, PeerConfig, ReturnEdge, ScreenEdge,
    generate_pairing_secret,
};
use discovery::{DiscoveredDevice, DiscoveryService, LocalBeaconInfo, PEER_TTL};
use net::{
    ClientCmd, ClientNetEvent, ClientServer, HostNetEvent, PeerCmd, PeerDisconnectKind, PeerLink,
};
use platform::{
    CaptureCmd, CaptureEvent, HostCapture, PermissionStatus, check_permissions, os_name,
};
use protocol::{
    HaEntityKind, HaEntitySpec, HostMessage, MAX_LINE_BYTES, PROTOCOL_VERSION, PluginMessage, Tone,
    read_bounded_line, write_message,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{self, BufReader, BufWriter},
    path::PathBuf,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};
use ui::{
    PeerConnState, PeerDraft, UiSnapshot, ViewTab, build_document, build_tray, status_summary,
};
use wire::{MAX_CLIPBOARD_BYTES, TlsIdentity};

const HOTKEY_RELEASE: &str = "release_kvm";
const HOTKEY_DEBOUNCE: Duration = Duration::from_millis(300);
const NOTICE_TTL: Duration = Duration::from_secs(6);
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// Return >=16 KiB burst allocations to the kernel immediately on macOS (matches `hexa-localsend`).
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

    // SAFETY: Delegates <16 KiB to `System` and >=16 KiB page-rounded buffers to anonymous `mmap`/`munmap`.
    unsafe impl GlobalAlloc for MmapThresholdAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if use_mmap(layout) {
                let Some(len) = round_up(layout.size()) else {
                    return std::ptr::null_mut();
                };
                // SAFETY: Anonymous private RW mapping of page-aligned length.
                let ptr =
                    unsafe { mmap(std::ptr::null_mut(), len, PROT_RW, MAP_PRIVATE_ANON, -1, 0) };
                if ptr == MAP_FAILED {
                    std::ptr::null_mut()
                } else {
                    ptr.cast::<u8>()
                }
            } else {
                // SAFETY: Standard system allocator fallback.
                unsafe { System.alloc(layout) }
            }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            if use_mmap(layout) {
                // SAFETY: Anonymous mmap memory is already zero-initialized by the OS.
                unsafe { self.alloc(layout) }
            } else {
                // SAFETY: Standard system allocator fallback.
                unsafe { System.alloc_zeroed(layout) }
            }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if use_mmap(layout) {
                if let Some(len) = round_up(layout.size()) {
                    // SAFETY: `ptr` and `len` match the prior `mmap` allocation.
                    unsafe {
                        munmap(ptr.cast::<c_void>(), len);
                    }
                }
            } else {
                // SAFETY: Matches prior `System.alloc`.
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
                // SAFETY: Both old and new allocations belong to `System`.
                return unsafe { System.realloc(ptr, layout, new_size) };
            }
            // SAFETY: Allocates new region, copies minimum size, frees old region.
            let next = unsafe { self.alloc(new_layout) };
            if !next.is_null() {
                // SAFETY: Non-overlapping valid regions up to `min(old, new)`.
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

/// Echo-suppressing clipboard tracker keyed by SHA-256 hash.
#[derive(Default)]
struct ClipboardTracker {
    last_hash: Option<[u8; 32]>,
    pending_reqs: HashMap<String, Option<String>>,
    next_seq: u64,
}

impl ClipboardTracker {
    fn hash_text(text: &str) -> [u8; 32] {
        Sha256::digest(text.as_bytes()).into()
    }

    fn next_req_id(&mut self, target_peer: Option<String>) -> String {
        self.next_seq = self.next_seq.wrapping_add(1);
        let id = format!("clip-{}", self.next_seq);
        self.pending_reqs.insert(id.clone(), target_peer);
        if self.pending_reqs.len() > 16 {
            self.pending_reqs.clear();
            self.pending_reqs.insert(id.clone(), None);
        }
        id
    }

    /// Returns `Some((target_peer, text))` only if local clipboard changed since last sync/receive.
    fn resolve_outgoing(&mut self, req_id: &str, text: String) -> Option<(Option<String>, String)> {
        let target = self.pending_reqs.remove(req_id)?;
        if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return None;
        }
        let h = Self::hash_text(&text);
        if self.last_hash == Some(h) {
            return None;
        }
        self.last_hash = Some(h);
        Some((target, text))
    }

    /// Record incoming clipboard text and return `true` if it should be written locally.
    fn accept_incoming(&mut self, text: &str) -> bool {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return false;
        }
        let h = Self::hash_text(text);
        if self.last_hash == Some(h) {
            return false;
        }
        self.last_hash = Some(h);
        true
    }
}

struct App {
    data_dir: PathBuf,
    config: KvmConfig,
    identity: TlsIdentity,
    tab: ViewTab,
    advanced_expanded: bool,
    perm: PermissionStatus,
    notice: Option<(Tone, String, Instant)>,
    hotkey_error: Option<String>,
    peer_draft: Option<PeerDraft>,

    // Runtime state
    runtime_gen: u64,
    discovery: DiscoveryService,
    discovered: HashMap<String, DiscoveredDevice>,
    host_capture: Option<HostCapture>,
    peer_links: HashMap<String, PeerLink>,
    peer_states: HashMap<String, PeerConnState>,
    active_peer_id: Option<String>,
    client_server: Option<ClientServer>,
    client_listening: bool,
    client_error: Option<String>,
    connected_host: Option<(String, String)>,
    client_receiving: bool,

    // Channels
    capture_tx: mpsc::Sender<CaptureEvent>,
    capture_rx: mpsc::Receiver<CaptureEvent>,
    host_net_tx: mpsc::Sender<HostNetEvent>,
    host_net_rx: mpsc::Receiver<HostNetEvent>,
    client_net_tx: mpsc::Sender<ClientNetEvent>,
    client_net_rx: mpsc::Receiver<ClientNetEvent>,
    disc_rx: mpsc::Receiver<DiscoveredDevice>,

    // Clipboard + UI diffing + cold-boot health check
    clipboard: ClipboardTracker,
    last_clip_poll: Instant,
    last_health_check: Instant,
    last_hotkey_toggle: Instant,
    last_status: Option<(String, Tone, String)>,
    last_ha_active: String,
    last_ha_enabled: bool,
    dirty_ui: bool,
    dirty_tray: bool,
}

impl App {
    fn new(data_dir: PathBuf) -> Result<Self> {
        let config = KvmConfig::load(&data_dir);
        let identity = TlsIdentity::load_or_generate(&data_dir)?;
        let perm = check_permissions();

        let (capture_tx, capture_rx) = mpsc::channel();
        let (host_net_tx, host_net_rx) = mpsc::channel();
        let (client_net_tx, client_net_rx) = mpsc::channel();
        let (disc_tx, disc_rx) = mpsc::channel();

        let discovery = DiscoveryService::start(
            LocalBeaconInfo {
                fingerprint: identity.fingerprint.clone(),
                name: config.device_name.clone(),
                role: config.role,
                os: os_name().to_owned(),
                port: config.port,
            },
            disc_tx,
        );

        let mut app = Self {
            data_dir,
            config,
            identity,
            tab: ViewTab::Overview,
            advanced_expanded: false,
            perm,
            notice: None,
            hotkey_error: None,
            peer_draft: None,
            runtime_gen: 0,
            discovery,
            discovered: HashMap::new(),
            host_capture: None,
            peer_links: HashMap::new(),
            peer_states: HashMap::new(),
            active_peer_id: None,
            client_server: None,
            client_listening: false,
            client_error: None,
            connected_host: None,
            client_receiving: false,
            capture_tx,
            capture_rx,
            host_net_tx,
            host_net_rx,
            client_net_tx,
            client_net_rx,
            disc_rx,
            clipboard: ClipboardTracker::default(),
            last_clip_poll: Instant::now(),
            last_health_check: Instant::now(),
            last_hotkey_toggle: Instant::now() - HOTKEY_DEBOUNCE,
            last_status: None,
            last_ha_active: String::new(),
            last_ha_enabled: false,
            dirty_ui: true,
            dirty_tray: true,
        };
        app.reconcile_runtime();
        Ok(app)
    }

    fn set_notice(&mut self, tone: Tone, msg: impl Into<String>) {
        self.notice = Some((tone, msg.into(), Instant::now() + NOTICE_TTL));
        self.dirty_ui = true;
    }

    fn save_config(&mut self) {
        if let Err(e) = self.config.save(&self.data_dir) {
            self.set_notice(Tone::Error, format!("Could not save config: {e}"));
        }
        self.discovery.update_info(LocalBeaconInfo {
            fingerprint: self.identity.fingerprint.clone(),
            name: self.config.device_name.clone(),
            role: self.config.role,
            os: os_name().to_owned(),
            port: self.config.port,
        });
    }

    fn stop_runtime(&mut self) {
        self.runtime_gen = self.runtime_gen.wrapping_add(1);
        if let Some(pid) = self.active_peer_id.take()
            && let Some(link) = self.peer_links.get(&pid)
        {
            link.send(PeerCmd::ReleaseAll);
        }
        if let Some(cap) = self.host_capture.take() {
            cap.send(CaptureCmd::Stop);
        }
        self.peer_links.clear();
        self.peer_states.clear();
        if let Some(srv) = self.client_server.take() {
            srv.send(ClientCmd::Stop);
            drop(srv);
        }
        while self.client_net_rx.try_recv().is_ok() {}
        while self.capture_rx.try_recv().is_ok() {}
        self.client_listening = false;
        self.client_error = None;
        self.connected_host = None;
        self.client_receiving = false;
    }

    fn reconcile_runtime(&mut self) {
        self.stop_runtime();
        self.dirty_ui = true;
        self.dirty_tray = true;

        if !self.config.enabled {
            return;
        }
        self.perm = check_permissions();
        if !self.perm.ok {
            return;
        }

        match self.config.role {
            DeviceRole::Host => {
                let Ok(tls_cfg) = self.identity.client_config() else {
                    self.set_notice(Tone::Error, "TLS client initialization failed");
                    return;
                };
                let tls_cfg = Arc::new(tls_cfg);
                for peer in &self.config.peers {
                    if !peer.enabled {
                        self.peer_states
                            .insert(peer.id.clone(), PeerConnState::Disabled);
                        continue;
                    }
                    self.peer_states
                        .insert(peer.id.clone(), PeerConnState::Connecting);
                    let link = PeerLink::spawn(
                        self.runtime_gen,
                        peer.clone(),
                        self.config.device_name.clone(),
                        self.identity.fingerprint.clone(),
                        self.config.pairing_secret.clone(),
                        Arc::clone(&tls_cfg),
                        self.host_net_tx.clone(),
                    );
                    self.peer_links.insert(peer.id.clone(), link);
                }
                match HostCapture::start(
                    self.connected_edges(),
                    keymap::HotkeyChord::parse(&self.config.release_hotkey),
                    self.capture_tx.clone(),
                ) {
                    Ok(cap) => self.host_capture = Some(cap),
                    Err(e) => {
                        self.set_notice(Tone::Error, format!("{e}"));
                    }
                }
            }
            DeviceRole::Client => {
                let srv = ClientServer::start(
                    self.config.port,
                    self.config.device_name.clone(),
                    self.config.pairing_secret.clone(),
                    self.config.client_return_edge,
                    self.config.swap_cmd_ctrl,
                    self.identity.clone(),
                    self.client_net_tx.clone(),
                );
                self.client_server = Some(srv);
            }
        }
    }

    fn connected_edges(&self) -> [bool; 4] {
        let mut edges = [false; 4];
        for peer in &self.config.peers {
            if peer.enabled
                && matches!(
                    self.peer_states.get(&peer.id),
                    Some(PeerConnState::Connected { .. })
                )
            {
                edges[peer.edge.to_wire() as usize] = true;
            }
        }
        edges
    }

    fn update_capture_edges(&self) {
        if let Some(cap) = self.host_capture.as_ref() {
            cap.send(CaptureCmd::SetEnabledEdges(self.connected_edges()));
        }
    }

    fn exit_remote_control(&mut self, edge: Option<ScreenEdge>, pos_norm: u16) {
        if let Some(pid) = self.active_peer_id.take()
            && let Some(link) = self.peer_links.get(&pid)
        {
            link.send(PeerCmd::ReleaseAll);
        }
        if let Some(cap) = self.host_capture.as_ref() {
            cap.send(CaptureCmd::ExitRemote { edge, pos_norm });
        }
        self.dirty_ui = true;
        self.dirty_tray = true;
    }

    fn toggle_pause_via_hotkey(&mut self) {
        if self.last_hotkey_toggle.elapsed() < HOTKEY_DEBOUNCE {
            return;
        }
        self.last_hotkey_toggle = Instant::now();
        self.config.enabled = !self.config.enabled;
        self.save_config();
        self.reconcile_runtime();
        if self.config.enabled {
            self.set_notice(Tone::Ok, "KVM resumed");
        } else {
            self.set_notice(Tone::Neutral, "KVM paused");
        }
    }

    fn enter_remote_peer<W: io::Write>(
        &mut self,
        peer_id: &str,
        entry_edge: ScreenEdge,
        pos_norm: u16,
        out: &mut W,
        from_manual_jump: bool,
    ) {
        if !matches!(
            self.peer_states.get(peer_id),
            Some(PeerConnState::Connected { .. })
        ) {
            return;
        }
        self.active_peer_id = Some(peer_id.to_owned());
        if from_manual_jump && let Some(cap) = self.host_capture.as_ref() {
            cap.send(CaptureCmd::EnterRemote);
        }
        if let Some(link) = self.peer_links.get(peer_id) {
            link.send(PeerCmd::Enter {
                entry_edge,
                pos_norm,
            });
        }
        if self.config.clipboard_mode != ClipboardMode::Off {
            let req_id = self.clipboard.next_req_id(Some(peer_id.to_owned()));
            let _ = write_message(out, &PluginMessage::ClipboardGet { req_id });
        }
        self.dirty_ui = true;
        self.dirty_tray = true;
    }

    fn request_clipboard_sync<W: io::Write>(&mut self, target_peer: Option<String>, out: &mut W) {
        if self.config.clipboard_mode == ClipboardMode::Off {
            return;
        }
        let req_id = self.clipboard.next_req_id(target_peer);
        let _ = write_message(out, &PluginMessage::ClipboardGet { req_id });
    }

    fn handle_host_msg<W: io::Write>(&mut self, msg: HostMessage, out: &mut W) -> bool {
        match msg {
            HostMessage::Shutdown => {
                self.stop_runtime();
                return false;
            }
            HostMessage::Action { id } => self.handle_action(&id, out),
            HostMessage::Toggle { id, value } => self.handle_toggle(&id, value),
            HostMessage::Input { id, value } => self.handle_input(&id, value),
            HostMessage::Select { id, value } => self.handle_select(&id, &value),
            HostMessage::ClipboardValue { req_id, text } => {
                if let Some((target_peer, text)) = self.clipboard.resolve_outgoing(&req_id, text) {
                    match self.config.role {
                        DeviceRole::Host => {
                            if let Some(pid) = target_peer {
                                if let Some(link) = self.peer_links.get(&pid) {
                                    link.send(PeerCmd::ClipboardText(text));
                                }
                            } else {
                                for (pid, link) in &self.peer_links {
                                    if matches!(
                                        self.peer_states.get(pid),
                                        Some(PeerConnState::Connected { .. })
                                    ) {
                                        link.send(PeerCmd::ClipboardText(text.clone()));
                                    }
                                }
                            }
                        }
                        DeviceRole::Client => {
                            if let Some(srv) = self.client_server.as_ref() {
                                srv.send(ClientCmd::SendClipboard(text));
                            }
                        }
                    }
                }
            }
            HostMessage::HotkeyPressed { id } if id == HOTKEY_RELEASE => {
                self.toggle_pause_via_hotkey();
            }
            HostMessage::HotkeyResult { id, ok, error } if id == HOTKEY_RELEASE => {
                self.hotkey_error = if ok { None } else { Some(error) };
                self.dirty_ui = true;
            }
            HostMessage::HotkeyRecorded { id, chord } if id == HOTKEY_RELEASE => {
                if !chord.trim().is_empty() {
                    self.config.release_hotkey = chord.trim().to_owned();
                    self.save_config();
                    if let Some(cap) = self.host_capture.as_ref() {
                        cap.send(CaptureCmd::SetPauseHotkey(keymap::HotkeyChord::parse(
                            &self.config.release_hotkey,
                        )));
                    }
                    let _ = write_message(
                        out,
                        &PluginMessage::RegisterHotkey {
                            id: HOTKEY_RELEASE.into(),
                            chord: self.config.release_hotkey.clone(),
                        },
                    );
                    self.dirty_ui = true;
                }
            }
            HostMessage::HaCommand { id, payload } if id == "kvm_enabled" => {
                let next =
                    payload.eq_ignore_ascii_case("on") || payload == "1" || payload == "true";
                if self.config.enabled != next {
                    self.config.enabled = next;
                    self.save_config();
                    self.reconcile_runtime();
                }
            }
            _ => {}
        }
        true
    }

    fn handle_action<W: io::Write>(&mut self, id: &str, out: &mut W) {
        match id {
            "tab:overview" | "tab:kvm" => {
                self.tab = ViewTab::Overview;
                self.dirty_ui = true;
            }
            "tab:settings" => {
                self.tab = ViewTab::Settings;
                self.dirty_ui = true;
            }
            "advanced_toggle" => {
                self.advanced_expanded = !self.advanced_expanded;
                self.dirty_ui = true;
            }
            "dismiss_notice" => {
                self.notice = None;
                self.dirty_ui = true;
            }
            "toggle_enabled" => {
                self.config.enabled = !self.config.enabled;
                self.save_config();
                self.reconcile_runtime();
            }
            "return_control" => {
                self.exit_remote_control(None, 32768);
            }
            "retry_runtime" => {
                self.reconcile_runtime();
            }
            "open_permissions" => {
                if let Some(url) = self.perm.settings_url {
                    let _ = write_message(
                        out,
                        &PluginMessage::OpenUrl {
                            url: url.to_owned(),
                        },
                    );
                }
            }
            "recheck_permissions" => {
                self.perm = check_permissions();
                if self.perm.ok && self.config.enabled {
                    self.reconcile_runtime();
                }
                self.dirty_ui = true;
            }
            "add_peer" => {
                self.peer_draft = Some(PeerDraft {
                    editing_id: None,
                    name: String::new(),
                    address: String::new(),
                    edge: self.config.first_free_edge(),
                    fingerprint: None,
                });
                self.dirty_ui = true;
            }
            "draft_cancel" => {
                self.peer_draft = None;
                self.dirty_ui = true;
            }
            "draft_save" => {
                let Some(draft) = self.peer_draft.clone() else {
                    return;
                };
                let addr = draft.address.trim().to_owned();
                if addr.is_empty() {
                    self.set_notice(Tone::Warn, "Enter the client computer's IP address");
                    return;
                }
                let name = if draft.name.trim().is_empty() {
                    addr.clone()
                } else {
                    draft.name.trim().to_owned()
                };
                let peer_id = draft.editing_id.unwrap_or_else(|| {
                    format!(
                        "peer-{}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis())
                            .unwrap_or(1)
                    )
                });
                let peer = PeerConfig {
                    id: peer_id,
                    name,
                    address: addr,
                    edge: draft.edge,
                    enabled: true,
                    fingerprint: draft.fingerprint,
                };
                if let Err(e) = self.config.upsert_peer(peer) {
                    self.set_notice(Tone::Error, format!("{e}"));
                    return;
                }
                self.peer_draft = None;
                self.save_config();
                if self.config.enabled && self.config.role == DeviceRole::Host {
                    self.reconcile_runtime();
                } else {
                    self.dirty_ui = true;
                    self.dirty_tray = true;
                }
            }
            "scan_lan" => {
                self.discovery.trigger_scan();
                self.set_notice(Tone::Accent, "Scanning LAN for Hexa-KVM devices...");
            }
            "sync_clipboard" => {
                self.clipboard.last_hash = None;
                self.request_clipboard_sync(None, out);
                self.set_notice(Tone::Ok, "Clipboard sync requested");
            }
            "copy_secret" => {
                let _ = write_message(
                    out,
                    &PluginMessage::ClipboardSet {
                        text: self.config.pairing_secret.clone(),
                    },
                );
                self.set_notice(Tone::Ok, "Pairing PIN copied to clipboard");
            }
            "regen_secret" => {
                self.config.pairing_secret = generate_pairing_secret();
                self.save_config();
                self.reconcile_runtime();
                self.set_notice(Tone::Ok, "Generated new pairing PIN");
            }
            "record_release_hotkey" => {
                let _ = write_message(
                    out,
                    &PluginMessage::RecordHotkey {
                        id: HOTKEY_RELEASE.into(),
                        current: self.config.release_hotkey.clone(),
                        title: "Hexa-KVM Pause Shortcut".into(),
                    },
                );
            }
            other => {
                if let Some(fp) = other.strip_prefix("add_disc:") {
                    if let Some(dev) = self.discovered.get(fp).cloned() {
                        let addr = format!("{}:{}", dev.ip, dev.port);
                        let existing = self
                            .config
                            .peers
                            .iter()
                            .find(|p| {
                                p.fingerprint.as_deref() == Some(dev.fingerprint.as_str())
                                    || p.normalized_socket_addr() == addr
                            })
                            .cloned();
                        self.peer_draft = Some(PeerDraft {
                            editing_id: existing.as_ref().map(|p| p.id.clone()),
                            name: existing
                                .as_ref()
                                .map(|p| p.name.clone())
                                .unwrap_or(dev.name),
                            address: addr,
                            edge: existing
                                .as_ref()
                                .map(|p| p.edge)
                                .unwrap_or_else(|| self.config.first_free_edge()),
                            fingerprint: Some(dev.fingerprint),
                        });
                        self.dirty_ui = true;
                    }
                } else if let Some(pid) = other.strip_prefix("edit:") {
                    if let Some(peer) = self.config.peers.iter().find(|p| p.id == pid).cloned() {
                        self.peer_draft = Some(PeerDraft {
                            editing_id: Some(peer.id),
                            name: peer.name,
                            address: peer.address,
                            edge: peer.edge,
                            fingerprint: peer.fingerprint,
                        });
                        self.dirty_ui = true;
                    }
                } else if let Some(pid) = other.strip_prefix("reconnect:") {
                    if let Some(link) = self.peer_links.get(pid) {
                        self.peer_states
                            .insert(pid.to_owned(), PeerConnState::Connecting);
                        link.send(PeerCmd::ReconnectNow);
                        self.dirty_ui = true;
                    }
                } else if let Some(pid) = other.strip_prefix("remove:") {
                    if self.active_peer_id.as_deref() == Some(pid) {
                        self.exit_remote_control(None, 32768);
                    }
                    self.config.peers.retain(|p| p.id != pid);
                    self.save_config();
                    if self.config.enabled && self.config.role == DeviceRole::Host {
                        self.reconcile_runtime();
                    } else {
                        self.dirty_ui = true;
                        self.dirty_tray = true;
                    }
                } else if let Some(pid) = other.strip_prefix("toggle_peer:") {
                    if let Some(mut peer) = self.config.peers.iter().find(|p| p.id == pid).cloned()
                    {
                        peer.enabled = !peer.enabled;
                        let _ = self.config.upsert_peer(peer);
                        self.save_config();
                        if self.config.enabled && self.config.role == DeviceRole::Host {
                            self.reconcile_runtime();
                        } else {
                            self.dirty_ui = true;
                            self.dirty_tray = true;
                        }
                    }
                } else if let Some(pid) = other.strip_prefix("edge_cycle:") {
                    if let Some(mut peer) = self.config.peers.iter().find(|p| p.id == pid).cloned()
                    {
                        peer.edge = match peer.edge {
                            ScreenEdge::Left => ScreenEdge::Right,
                            ScreenEdge::Right => ScreenEdge::Top,
                            ScreenEdge::Top => ScreenEdge::Bottom,
                            ScreenEdge::Bottom => ScreenEdge::Left,
                        };
                        let _ = self.config.upsert_peer(peer);
                        self.save_config();
                        if self.config.enabled && self.config.role == DeviceRole::Host {
                            self.reconcile_runtime();
                        } else {
                            self.dirty_ui = true;
                            self.dirty_tray = true;
                        }
                    }
                } else if let Some(pid) = other.strip_prefix("jump:") {
                    if self.active_peer_id.as_deref() == Some(pid) {
                        self.exit_remote_control(None, 32768);
                    } else if let Some(edge) = self
                        .config
                        .peers
                        .iter()
                        .find(|p| p.id == pid)
                        .map(|p| p.edge)
                    {
                        self.enter_remote_peer(pid, edge.opposite(), 32768, out, true);
                    }
                }
            }
        }
    }

    fn handle_toggle(&mut self, id: &str, value: bool) {
        match id {
            "enabled" => {
                self.config.enabled = value;
                self.save_config();
                self.reconcile_runtime();
            }
            "clipboard_enabled" => {
                self.config.clipboard_mode = if value {
                    ClipboardMode::OnSwitch
                } else {
                    ClipboardMode::Off
                };
                self.save_config();
                self.dirty_ui = true;
                self.dirty_tray = true;
            }
            "swap_cmd_ctrl" => {
                self.config.swap_cmd_ctrl = value;
                self.save_config();
                if let Some(srv) = self.client_server.as_ref() {
                    srv.send(ClientCmd::UpdateOptions {
                        return_edge: self.config.client_return_edge,
                        swap_cmd_ctrl: self.config.swap_cmd_ctrl,
                    });
                }
                self.dirty_ui = true;
            }
            "show_tray" => {
                self.config.show_tray = value;
                self.save_config();
                self.dirty_ui = true;
                self.dirty_tray = true;
            }
            _ => {}
        }
    }

    fn handle_input(&mut self, id: &str, value: String) {
        match id {
            "draft_name" => {
                if let Some(d) = self.peer_draft.as_mut() {
                    d.name = value;
                }
            }
            "draft_address" => {
                if let Some(d) = self.peer_draft.as_mut() {
                    d.address = value;
                }
            }
            "device_name" => {
                let clean = value.trim().to_owned();
                if !clean.is_empty() {
                    self.config.device_name = clean;
                    self.save_config();
                    self.reconcile_runtime();
                    self.set_notice(Tone::Ok, "Device name updated");
                }
            }
            "port" => match value.trim().parse::<u16>() {
                Ok(p) if p >= 1024 => {
                    self.config.port = p;
                    self.save_config();
                    self.reconcile_runtime();
                    self.set_notice(Tone::Ok, format!("Port updated to {p}"));
                }
                _ => self.set_notice(Tone::Warn, "Port must be between 1024 and 65535"),
            },
            "pairing_secret" => {
                let clean = value.trim().to_owned();
                if clean.len() < 4 {
                    self.set_notice(
                        Tone::Warn,
                        "Pairing PIN/secret must be at least 4 characters",
                    );
                } else {
                    self.config.pairing_secret = clean;
                    self.save_config();
                    self.reconcile_runtime();
                    self.set_notice(Tone::Ok, "Pairing secret updated");
                }
            }
            _ => {}
        }
    }

    fn handle_select(&mut self, id: &str, value: &str) {
        match id {
            "role" => {
                if let Some(role) = DeviceRole::from_str(value)
                    && self.config.role != role
                {
                    self.config.role = role;
                    self.peer_draft = None;
                    self.save_config();
                    self.reconcile_runtime();
                }
            }
            "draft_edge" => {
                if let Some(edge) = ScreenEdge::from_str(value)
                    && let Some(d) = self.peer_draft.as_mut()
                {
                    d.edge = edge;
                    self.dirty_ui = true;
                }
            }
            "client_return_edge" => {
                if let Some(re) = ReturnEdge::from_str(value) {
                    self.config.client_return_edge = re;
                    self.save_config();
                    if let Some(srv) = self.client_server.as_ref() {
                        srv.send(ClientCmd::UpdateOptions {
                            return_edge: re,
                            swap_cmd_ctrl: self.config.swap_cmd_ctrl,
                        });
                    }
                    self.dirty_ui = true;
                }
            }
            "clipboard_mode" => {
                if let Some(mode) = ClipboardMode::from_str(value) {
                    self.config.clipboard_mode = mode;
                    self.save_config();
                    self.dirty_ui = true;
                    self.dirty_tray = true;
                }
            }
            _ => {}
        }
    }

    fn poll_events<W: io::Write>(&mut self, out: &mut W) {
        // 1. Capture events (Host)
        while let Ok(ev) = self.capture_rx.try_recv() {
            match ev {
                CaptureEvent::EdgeCrossed { edge, pos_norm } => {
                    if let Some(pid) = self.config.peer_on_edge(edge).map(|p| p.id.clone()) {
                        self.enter_remote_peer(&pid, edge.opposite(), pos_norm, out, false);
                    } else {
                        self.exit_remote_control(Some(edge), pos_norm);
                    }
                }
                CaptureEvent::Input(input) => {
                    let mapped = match input {
                        wire::InputEvent::Key { evdev, pressed } => wire::InputEvent::Key {
                            evdev: keymap::maybe_swap_cmd_ctrl(evdev, self.config.swap_cmd_ctrl),
                            pressed,
                        },
                        other => other,
                    };
                    if let Some(pid) = self.active_peer_id.as_deref()
                        && let Some(link) = self.peer_links.get(pid)
                    {
                        link.send(PeerCmd::Input(mapped));
                    }
                }
                CaptureEvent::EmergencyRelease => {
                    self.toggle_pause_via_hotkey();
                }
            }
        }

        // 2. Host network events
        while let Ok(ev) = self.host_net_rx.try_recv() {
            match ev {
                HostNetEvent::PeerConnected {
                    gen_id,
                    peer_id,
                    remote_name,
                    remote_os,
                    remote_fingerprint,
                } if gen_id == self.runtime_gen => {
                    // Persist stable fingerprint on first connect so future DHCP IP changes auto-heal.
                    if !remote_fingerprint.is_empty()
                        && let Some(peer) = self.config.peers.iter_mut().find(|p| p.id == peer_id)
                        && peer.fingerprint.as_deref() != Some(remote_fingerprint.as_str())
                    {
                        peer.fingerprint = Some(remote_fingerprint);
                        self.save_config();
                    }
                    self.peer_states.insert(
                        peer_id,
                        PeerConnState::Connected {
                            remote_name,
                            remote_os,
                        },
                    );
                    self.update_capture_edges();
                    self.dirty_ui = true;
                    self.dirty_tray = true;
                }
                HostNetEvent::PeerDisconnected {
                    gen_id,
                    peer_id,
                    kind,
                } if gen_id == self.runtime_gen => {
                    if self.active_peer_id.as_deref() == Some(peer_id.as_str()) {
                        self.exit_remote_control(None, 32768);
                    }
                    let next_state = match kind {
                        PeerDisconnectKind::Offline => PeerConnState::Offline,
                        PeerDisconnectKind::AuthFailed => PeerConnState::AuthFailed,
                        PeerDisconnectKind::Other(msg) => PeerConnState::Error(msg),
                    };
                    self.peer_states.insert(peer_id, next_state);
                    self.update_capture_edges();
                    self.dirty_ui = true;
                    self.dirty_tray = true;
                }
                HostNetEvent::PeerLeave {
                    gen_id,
                    peer_id,
                    pos_norm,
                } if gen_id == self.runtime_gen => {
                    if self.active_peer_id.as_deref() == Some(peer_id.as_str()) {
                        let edge = self
                            .config
                            .peers
                            .iter()
                            .find(|p| p.id == peer_id)
                            .map(|p| p.edge);
                        self.exit_remote_control(edge, pos_norm);
                    }
                }
                HostNetEvent::ClipboardReceived { gen_id, text }
                    if gen_id == self.runtime_gen
                        && self.config.clipboard_mode != ClipboardMode::Off
                        && self.clipboard.accept_incoming(&text) =>
                {
                    let _ = write_message(out, &PluginMessage::ClipboardSet { text });
                }
                _ => {}
            }
        }

        // 3. Client network events
        while let Ok(ev) = self.client_net_rx.try_recv() {
            match ev {
                ClientNetEvent::Listening => {
                    self.client_listening = true;
                    self.client_error = None;
                    self.dirty_ui = true;
                    self.dirty_tray = true;
                }
                ClientNetEvent::ListenError(e) => {
                    self.client_listening = false;
                    self.client_error = Some(e);
                    self.dirty_ui = true;
                    self.dirty_tray = true;
                }
                ClientNetEvent::HostConnected { name, os } => {
                    self.connected_host = Some((name, os));
                    self.dirty_ui = true;
                    self.dirty_tray = true;
                }
                ClientNetEvent::HostDisconnected => {
                    self.connected_host = None;
                    self.client_receiving = false;
                    self.dirty_ui = true;
                    self.dirty_tray = true;
                }
                ClientNetEvent::RemoteActive(active) => {
                    self.client_receiving = active;
                    self.dirty_ui = true;
                    self.dirty_tray = true;
                }
                ClientNetEvent::ClipboardReceived { text } => {
                    if self.config.clipboard_mode != ClipboardMode::Off
                        && self.clipboard.accept_incoming(&text)
                    {
                        let _ = write_message(out, &PluginMessage::ClipboardSet { text });
                    }
                }
                ClientNetEvent::RequestClipboardPush => {
                    self.request_clipboard_sync(None, out);
                }
            }
        }

        // 4. Discovery updates, DHCP IP auto-heal, instant peer wakeup + expiry
        let mut disc_changed = false;
        let mut new_devs = Vec::new();
        while let Ok(dev) = self.disc_rx.try_recv() {
            new_devs.push(dev.clone());
            self.discovered.insert(dev.fingerprint.clone(), dev);
            disc_changed = true;
        }
        if !new_devs.is_empty() && self.config.enabled && self.config.role == DeviceRole::Host {
            let mut address_updated = false;
            let mut fingerprint_updated = false;
            for dev in &new_devs {
                if dev.role != DeviceRole::Client {
                    continue;
                }
                let new_addr = format!("{}:{}", dev.ip, dev.port);
                if let Some(peer) = self.config.peers.iter_mut().find(|p| {
                    p.enabled
                        && (p.fingerprint.as_deref() == Some(dev.fingerprint.as_str())
                            || p.normalized_socket_addr() == new_addr)
                }) {
                    // Auto-update peer IP if DHCP lease changed after reboot.
                    if peer.normalized_socket_addr() != new_addr {
                        peer.address = new_addr;
                        peer.fingerprint = Some(dev.fingerprint.clone());
                        address_updated = true;
                    } else if peer.fingerprint.is_none() {
                        peer.fingerprint = Some(dev.fingerprint.clone());
                        fingerprint_updated = true;
                    }
                    // Wake an offline/retrying PeerLink immediately when peer comes online.
                    if !matches!(
                        self.peer_states.get(&peer.id),
                        Some(PeerConnState::Connected { .. })
                    ) && let Some(link) = self.peer_links.get(&peer.id)
                    {
                        link.send(PeerCmd::ReconnectNow);
                    }
                }
            }
            if address_updated {
                self.save_config();
                self.reconcile_runtime();
            } else if fingerprint_updated {
                let _ = self.config.save(&self.data_dir);
            }
        }
        let before = self.discovered.len();
        self.discovered
            .retain(|_, d| d.last_seen.elapsed() < PEER_TTL);
        if disc_changed || self.discovered.len() != before {
            self.dirty_ui = true;
        }

        // 5. Cold-boot / permission / transient-failure auto-recovery (every 5s)
        if self.config.enabled && self.last_health_check.elapsed() >= HEALTH_CHECK_INTERVAL {
            self.last_health_check = Instant::now();
            if !self.perm.ok {
                let next_perm = check_permissions();
                if next_perm.ok {
                    self.perm = next_perm;
                    self.reconcile_runtime();
                }
            } else {
                match self.config.role {
                    DeviceRole::Host if self.host_capture.is_none() => {
                        if let Ok(cap) = HostCapture::start(
                            self.connected_edges(),
                            keymap::HotkeyChord::parse(&self.config.release_hotkey),
                            self.capture_tx.clone(),
                        ) {
                            self.host_capture = Some(cap);
                            self.dirty_ui = true;
                        }
                    }
                    DeviceRole::Client if self.client_error.is_some() => {
                        self.reconcile_runtime();
                    }
                    _ => {}
                }
            }
        }

        // 5. Notice expiry
        if let Some((_, _, exp)) = self.notice.as_ref()
            && Instant::now() >= *exp
        {
            self.notice = None;
            self.dirty_ui = true;
        }

        // 6. Continuous clipboard sync polling
        if self.config.enabled
            && self.config.clipboard_mode == ClipboardMode::Continuous
            && self.last_clip_poll.elapsed() >= CLIPBOARD_POLL_INTERVAL
        {
            self.last_clip_poll = Instant::now();
            let has_connection = match self.config.role {
                DeviceRole::Host => self
                    .peer_states
                    .values()
                    .any(|s| matches!(s, PeerConnState::Connected { .. })),
                DeviceRole::Client => self.connected_host.is_some(),
            };
            if has_connection {
                self.request_clipboard_sync(None, out);
            }
        }
    }

    fn emit_updates<W: io::Write>(&mut self, out: &mut W) {
        let mut disc_list: Vec<DiscoveredDevice> = self.discovered.values().cloned().collect();
        disc_list.sort_by(|a, b| a.name.cmp(&b.name));

        let snap = UiSnapshot {
            tab: self.tab,
            advanced_expanded: self.advanced_expanded,
            config: &self.config,
            perm: &self.perm,
            peer_states: &self.peer_states,
            active_peer_id: self.active_peer_id.as_deref(),
            discovered: &disc_list,
            peer_draft: self.peer_draft.as_ref(),
            client_listening: self.client_listening,
            client_error: self.client_error.as_deref(),
            connected_host: self
                .connected_host
                .as_ref()
                .map(|(n, o)| (n.as_str(), o.as_str())),
            client_receiving: self.client_receiving,
            notice: self.notice.as_ref().map(|(t, m, _)| (*t, m.as_str())),
            hotkey_error: self.hotkey_error.as_deref(),
        };

        let status = status_summary(&snap);
        if self.last_status.as_ref() != Some(&status) {
            let _ = write_message(
                out,
                &PluginMessage::Status {
                    badge: status.0.clone(),
                    tone: status.1,
                    detail: status.2.clone(),
                },
            );
            self.last_status = Some(status);
        }

        if self.dirty_ui {
            let doc = build_document(&snap);
            let _ = write_message(out, &PluginMessage::Ui { doc });
            self.dirty_ui = false;
        }

        if self.dirty_tray {
            let item = build_tray(&snap);
            let _ = write_message(
                out,
                &PluginMessage::Tray {
                    item,
                    items: Vec::new(),
                },
            );
            self.dirty_tray = false;
        }

        // Home Assistant state updates
        let active_name = self
            .active_peer_id
            .as_deref()
            .and_then(|pid| self.config.peers.iter().find(|p| p.id == pid))
            .map(|p| p.name.clone())
            .unwrap_or_else(|| self.config.device_name.clone());
        if active_name != self.last_ha_active {
            let _ = write_message(
                out,
                &PluginMessage::HaState {
                    id: "active_device".into(),
                    state: active_name.clone(),
                },
            );
            self.last_ha_active = active_name;
        }
        if self.config.enabled != self.last_ha_enabled {
            let _ = write_message(
                out,
                &PluginMessage::HaState {
                    id: "kvm_enabled".into(),
                    state: if self.config.enabled { "ON" } else { "OFF" }.into(),
                },
            );
            self.last_ha_enabled = self.config.enabled;
        }
    }
}

fn main() -> Result<()> {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    // Wait for Host Init message
    let data_dir = loop {
        let Some(line) = read_bounded_line(&mut reader, MAX_LINE_BYTES)? else {
            return Ok(());
        };
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(HostMessage::Init { data_dir, .. }) = serde_json::from_str::<HostMessage>(&line) {
            break PathBuf::from(data_dir);
        }
    };

    let mut app = App::new(data_dir)?;

    write_message(
        &mut out,
        &PluginMessage::Ready {
            protocol: PROTOCOL_VERSION,
            status: format!("{} ready", app.config.device_name),
        },
    )?;

    // Register Home Assistant entities and emergency release hotkey
    let _ = write_message(
        &mut out,
        &PluginMessage::HaRegister {
            entities: vec![
                HaEntitySpec {
                    id: "kvm_enabled".into(),
                    kind: HaEntityKind::Switch,
                    name: "KVM Active".into(),
                    icon: Some("mdi:keyboard-settings".into()),
                    state: Some(if app.config.enabled { "ON" } else { "OFF" }.into()),
                },
                HaEntitySpec {
                    id: "active_device".into(),
                    kind: HaEntityKind::Sensor,
                    name: "KVM Active Computer".into(),
                    icon: Some("mdi:monitor-multiple".into()),
                    state: Some(app.config.device_name.clone()),
                },
            ],
            plugin_switch: true,
        },
    );
    app.last_ha_enabled = app.config.enabled;
    app.last_ha_active = app.config.device_name.clone();

    let _ = write_message(
        &mut out,
        &PluginMessage::RegisterHotkey {
            id: HOTKEY_RELEASE.into(),
            chord: app.config.release_hotkey.clone(),
        },
    );

    app.emit_updates(&mut out);

    // Stdin reader thread so main coordinator wakes smoothly for input/network/UI events
    let (host_tx, host_rx) = mpsc::channel::<Option<HostMessage>>();
    drop(reader);
    thread::Builder::new()
        .name("kvm-stdin".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            loop {
                match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
                    Ok(Some(line)) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        if let Ok(msg) = serde_json::from_str::<HostMessage>(&line)
                            && host_tx.send(Some(msg)).is_err()
                        {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => {
                        let _ = host_tx.send(None);
                        break;
                    }
                }
            }
        })?;

    loop {
        while let Ok(item) = host_rx.try_recv() {
            match item {
                Some(msg) => {
                    if !app.handle_host_msg(msg, &mut out) {
                        return Ok(());
                    }
                }
                None => {
                    app.stop_runtime();
                    return Ok(());
                }
            }
        }
        app.poll_events(&mut out);
        app.emit_updates(&mut out);
        thread::sleep(Duration::from_millis(if app.active_peer_id.is_some() {
            2
        } else {
            16
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_tracker_suppresses_echo_loops() {
        let mut tracker = ClipboardTracker::default();
        assert!(tracker.accept_incoming("hello world"));
        // Same text received again is ignored
        assert!(!tracker.accept_incoming("hello world"));
        // Outgoing poll seeing the exact same text does NOT bounce it back
        let req = tracker.next_req_id(None);
        assert!(
            tracker
                .resolve_outgoing(&req, "hello world".into())
                .is_none()
        );
        // New local clipboard text IS sent
        let req2 = tracker.next_req_id(Some("p1".into()));
        assert_eq!(
            tracker.resolve_outgoing(&req2, "copied locally".into()),
            Some((Some("p1".into()), "copied locally".into()))
        );
    }
}
