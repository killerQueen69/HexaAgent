//! LocalSend v2.1 HTTPS server (`hyper` + `tokio-rustls`) + minimal Web Share download endpoints.
use crate::{
    discovery::{LocalInfo, Peer},
    identity::Identity,
    protocol::{
        DeviceType, FileDto, InfoDto, LOCALSEND_VERSION, PrepareUploadRequest,
        PrepareUploadResponse, RegisterDto,
    },
    storage::{Settings, sanitize_display, sanitize_filename, sanitize_relative_path, unique_path},
};
use anyhow::{Context, Result};
use bytes::Bytes;
use futures_util::TryStreamExt;
use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Frame, Incoming},
    header,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    fs::File,
    io::{AsyncWriteExt, BufWriter},
    net::TcpListener,
    sync::{Mutex, mpsc, oneshot},
};
use tokio_rustls::TlsAcceptor;
use tokio_util::{io::ReaderStream, sync::CancellationToken};
use uuid::Uuid;

const SMALL_BODY_LIMIT: usize = 2 * 1024 * 1024;
const MAX_TEXT_MESSAGE_BYTES: u64 = 1024 * 1024;
const WRITE_BUFFER_BYTES: usize = 512 * 1024;
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONCURRENT_CONNS: usize = 32;
const MAX_CONNS_PER_IP: usize = 8;
const MAX_PIN_ATTEMPTS: u32 = 3;
const MAX_PIN_TRACKED_IPS: usize = 200;
const MAX_UPLOAD_ATTEMPTS: u8 = 3;
const ACCEPT_BACKOFF_MIN: Duration = Duration::from_millis(50);
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(1);
const ACCEPT_FAILURE_LIMIT: u32 = 100;

#[derive(Clone, Debug)]
pub struct SharedWebFile {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub path: PathBuf,
}

#[derive(Debug)]
pub enum PrepareDecision {
    Accept(HashSet<String>),
    Decline,
}

#[derive(Debug)]
pub enum ServerEvent {
    PeerRegistered(Peer),
    IncomingOffer {
        session_id: String,
        sender_alias: String,
        sender_ip: IpAddr,
        files: Vec<FileDto>,
        decision_tx: oneshot::Sender<PrepareDecision>,
    },
    OfferExpired {
        session_id: String,
    },
    ReceiveProgress {
        file_name: String,
        received_bytes: u64,
        total_bytes: u64,
    },
    ReceiveFinished {
        saved_paths: Vec<PathBuf>,
        received_texts: Vec<String>,
        sender_alias: String,
    },
    ReceiveFailed {
        reason: String,
    },
    RemoteSendCancelled {
        peer_ip: IpAddr,
        session_id: String,
    },
    ListenerFailed {
        error: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileStatus {
    Pending,
    InProgress,
    Finished,
}

struct SessionFile {
    token: String,
    dto: FileDto,
    status: FileStatus,
    attempts: u8,
}

struct PendingSession {
    session_id: String,
    sender_ip: IpAddr,
    cancel: CancellationToken,
}

enum SessionSlot {
    Pending(PendingSession),
    Active(ActiveSession),
}

struct ActiveSession {
    session_id: String,
    sender_ip: IpAddr,
    sender_alias: String,
    files: HashMap<String, SessionFile>,
    saved_paths: Vec<PathBuf>,
    received_texts: Vec<String>,
    total_bytes: u64,
    received_bytes: Arc<AtomicU64>,
    started_at: Instant,
    last_activity_secs: Arc<AtomicU64>,
    finalizing: Arc<AtomicUsize>,
    cancel: CancellationToken,
}

impl ActiveSession {
    fn touch(&self) {
        self.last_activity_secs
            .store(self.started_at.elapsed().as_secs(), Ordering::Relaxed);
    }

    fn idle_elapsed(&self) -> Duration {
        let now = self.started_at.elapsed().as_secs();
        let last = self.last_activity_secs.load(Ordering::Relaxed);
        Duration::from_secs(now.saturating_sub(last))
    }

    fn is_complete(&self) -> bool {
        self.files
            .values()
            .all(|f| f.status == FileStatus::Finished)
    }
}

struct ConnLimiter {
    max_total: usize,
    max_per_ip: usize,
    counts: std::sync::Mutex<(usize, HashMap<IpAddr, usize>)>,
}

struct ConnPermit {
    limiter: Arc<ConnLimiter>,
    ip: Option<IpAddr>,
}

impl ConnLimiter {
    fn new(max_total: usize, max_per_ip: usize) -> Arc<Self> {
        Arc::new(Self {
            max_total,
            max_per_ip,
            counts: std::sync::Mutex::new((0, HashMap::new())),
        })
    }

    fn try_acquire(self: &Arc<Self>, ip: IpAddr) -> Option<ConnPermit> {
        let tracked = (!ip.is_loopback()).then_some(ip);
        let mut guard = self.counts.lock().unwrap();
        if guard.0 >= self.max_total {
            return None;
        }
        if let Some(peer) = tracked {
            let entry = guard.1.entry(peer).or_default();
            if *entry >= self.max_per_ip {
                return None;
            }
            *entry += 1;
        }
        guard.0 += 1;
        Some(ConnPermit {
            limiter: Arc::clone(self),
            ip: tracked,
        })
    }
}

impl Drop for ConnPermit {
    fn drop(&mut self) {
        let mut guard = self.limiter.counts.lock().unwrap();
        guard.0 = guard.0.saturating_sub(1);
        if let Some(peer) = self.ip
            && let Some(count) = guard.1.get_mut(&peer)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                guard.1.remove(&peer);
            }
        }
    }
}

fn is_transient_accept_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::Interrupted
    )
}

fn is_resource_accept_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::OutOfMemory {
        return true;
    }
    #[cfg(target_os = "macos")]
    return matches!(err.raw_os_error(), Some(12 | 23 | 24 | 55)); // ENOMEM, ENFILE, EMFILE, ENOBUFS
    #[cfg(all(unix, not(target_os = "macos")))]
    return matches!(err.raw_os_error(), Some(12 | 23 | 24 | 105)); // ENOMEM, ENFILE, EMFILE, ENOBUFS
    #[cfg(windows)]
    return matches!(err.raw_os_error(), Some(10024 | 10055)); // WSAEMFILE, WSAENOBUFS
    #[allow(unreachable_code)]
    false
}

struct FinalizeGuard(Arc<AtomicUsize>);

impl FinalizeGuard {
    fn enter(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }
}

impl Drop for FinalizeGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct ServerShared {
    pub identity: Identity,
    pub settings: RwLock<Settings>,
    pub web_files: RwLock<Vec<SharedWebFile>>,
    pub events: mpsc::UnboundedSender<ServerEvent>,
    active: Mutex<Option<SessionSlot>>,
    pin_attempts: Mutex<HashMap<IpAddr, u32>>,
}

impl ServerShared {
    pub fn new(
        identity: Identity,
        settings: Settings,
        events: mpsc::UnboundedSender<ServerEvent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            identity,
            settings: RwLock::new(settings),
            web_files: RwLock::new(Vec::new()),
            events,
            active: Mutex::new(None),
            pin_attempts: Mutex::new(HashMap::new()),
        })
    }

    pub fn local_info(&self) -> LocalInfo {
        let s = self.settings.read().unwrap();
        LocalInfo {
            alias: s.alias.clone(),
            fingerprint: self.identity.fingerprint.clone(),
            port: s.port,
            download: s.web_share,
        }
    }

    pub async fn clear_pin_attempts(&self) {
        self.pin_attempts.lock().await.clear();
    }

    async fn check_pin(
        &self,
        peer_ip: IpAddr,
        provided: Option<&str>,
        required: &str,
    ) -> Result<(), (StatusCode, &'static str)> {
        if required.is_empty() {
            return Ok(());
        }
        let mut attempts = self.pin_attempts.lock().await;
        let count = attempts.get(&peer_ip).copied().unwrap_or(0);
        if count >= MAX_PIN_ATTEMPTS {
            return Err((StatusCode::TOO_MANY_REQUESTS, "Too many PIN attempts"));
        }
        match provided {
            Some(pin) if pin == required => {
                attempts.remove(&peer_ip);
                Ok(())
            }
            Some(_) => {
                if attempts.len() >= MAX_PIN_TRACKED_IPS && !attempts.contains_key(&peer_ip) {
                    attempts.clear();
                }
                attempts.insert(peer_ip, count + 1);
                Err((StatusCode::UNAUTHORIZED, "Invalid PIN"))
            }
            None => Err((StatusCode::UNAUTHORIZED, "PIN required")),
        }
    }

    pub async fn cancel_active(&self) {
        let mut guard = self.active.lock().await;
        match guard.take() {
            Some(SessionSlot::Active(session)) => {
                session.cancel.cancel();
                let _ = self.events.send(ServerEvent::ReceiveFailed {
                    reason: "Cancelled".into(),
                });
            }
            Some(SessionSlot::Pending(pending)) => {
                pending.cancel.cancel();
                let _ = self.events.send(ServerEvent::OfferExpired {
                    session_id: pending.session_id,
                });
            }
            None => {}
        }
    }

    /// Clear an active receive session that has gone idle past `SESSION_IDLE_TIMEOUT`
    /// (e.g. sender abandoned after `prepare-upload` without uploading or calling `/cancel`).
    pub async fn expire_stale_session(&self) -> bool {
        let mut guard = self.active.lock().await;
        let is_stale = matches!(
            guard.as_ref(),
            Some(SessionSlot::Active(s))
                if s.finalizing.load(Ordering::Acquire) == 0
                    && s.idle_elapsed() >= SESSION_IDLE_TIMEOUT
        );
        if is_stale && let Some(SessionSlot::Active(session)) = guard.take() {
            eprintln!(
                "localsend receive session {} from {} timed out after {}s idle ({}/{} bytes)",
                session.session_id,
                session.sender_alias,
                session.idle_elapsed().as_secs(),
                session.received_bytes.load(Ordering::Relaxed),
                session.total_bytes
            );
            session.cancel.cancel();
            let _ = self.events.send(ServerEvent::ReceiveFailed {
                reason: "Transfer timed out".into(),
            });
            return true;
        }
        false
    }

    async fn fail_session(&self, session_id: &str, reason: String) {
        let mut guard = self.active.lock().await;
        let matches = matches!(
            guard.as_ref(),
            Some(SessionSlot::Active(s)) if s.session_id == session_id
        );
        if matches && let Some(SessionSlot::Active(session)) = guard.take() {
            session.cancel.cancel();
            let _ = self.events.send(ServerEvent::ReceiveFailed { reason });
        }
    }
}

/// Clears a `Pending` slot and dismisses the offer UI if `prepare-upload` is dropped
/// (e.g. sender disconnected before the user accepted or declined).
struct PendingSessionGuard {
    shared: Arc<ServerShared>,
    session_id: String,
    armed: bool,
}

impl PendingSessionGuard {
    fn new(shared: Arc<ServerShared>, session_id: String) -> Self {
        Self {
            shared,
            session_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    async fn clear(&mut self) {
        self.armed = false;
        let mut guard = self.shared.active.lock().await;
        if matches!(
            guard.as_ref(),
            Some(SessionSlot::Pending(p)) if p.session_id == self.session_id
        ) {
            *guard = None;
        }
    }
}

impl Drop for PendingSessionGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let session_id = std::mem::take(&mut self.session_id);
        tokio::spawn(async move {
            let mut guard = shared.active.lock().await;
            if matches!(
                guard.as_ref(),
                Some(SessionSlot::Pending(p)) if p.session_id == session_id
            ) {
                *guard = None;
            }
            drop(guard);
            let _ = shared.events.send(ServerEvent::OfferExpired { session_id });
        });
    }
}

/// Fails the active upload session if an upload handler future is dropped mid-stream
/// (e.g. TCP connection reset by peer), preventing the session from hanging until idle timeout.
struct UploadGuard {
    shared: Arc<ServerShared>,
    session_id: String,
    file_name: String,
    part_path: Option<PathBuf>,
    armed: bool,
}

impl UploadGuard {
    fn new(shared: Arc<ServerShared>, session_id: String, file_name: String) -> Self {
        Self {
            shared,
            session_id,
            file_name,
            part_path: None,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let session_id = std::mem::take(&mut self.session_id);
        let file_name = std::mem::take(&mut self.file_name);
        let part_path = self.part_path.take();
        tokio::spawn(async move {
            if let Some(p) = part_path {
                let _ = tokio::fs::remove_file(p).await;
            }
            shared
                .fail_session(&session_id, format!("Upload aborted for {file_name}"))
                .await;
        });
    }
}

pub async fn spawn_https_server(
    bind_addr: SocketAddr,
    shared: Arc<ServerShared>,
    cancel: CancellationToken,
) -> Result<SocketAddr> {
    let domain = if bind_addr.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let sock = socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
    sock.set_reuse_address(true)?;
    sock.set_nonblocking(true)?;
    sock.bind(&bind_addr.into())
        .with_context(|| format!("Could not bind HTTPS server on {bind_addr}"))?;
    sock.listen(64)?;
    let listener = TcpListener::from_std(sock.into())?;
    let local_addr = listener.local_addr()?;
    let tls_cfg = shared.identity.server_config()?;
    let acceptor = TlsAcceptor::from(tls_cfg);

    let conn_limiter = ConnLimiter::new(MAX_CONCURRENT_CONNS, MAX_CONNS_PER_IP);
    tokio::spawn(async move {
        let mut accept_backoff = ACCEPT_BACKOFF_MIN;
        let mut accept_failures = 0u32;
        loop {
            let accept = tokio::select! {
                _ = cancel.cancelled() => break,
                res = listener.accept() => res,
            };
            let (stream, peer_addr) = match accept {
                Ok(accepted) => {
                    accept_backoff = ACCEPT_BACKOFF_MIN;
                    accept_failures = 0;
                    accepted
                }
                Err(err) => {
                    if is_resource_accept_error(&err) {
                        eprintln!("localsend accept resource limit: {err}");
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(accept_backoff) => {}
                        }
                        accept_backoff = (accept_backoff * 2).min(ACCEPT_BACKOFF_MAX);
                        continue;
                    }
                    accept_failures += 1;
                    if is_transient_accept_error(&err) && accept_failures < ACCEPT_FAILURE_LIMIT {
                        continue;
                    }
                    eprintln!(
                        "localsend HTTPS listener failed after {accept_failures} error(s): {err}"
                    );
                    let _ = shared.events.send(ServerEvent::ListenerFailed {
                        error: err.to_string(),
                    });
                    break;
                }
            };
            let Some(permit) = conn_limiter.try_acquire(peer_addr.ip()) else {
                drop(stream);
                continue;
            };
            let acceptor = acceptor.clone();
            let shared = Arc::clone(&shared);
            let conn_cancel = cancel.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ = stream.set_nodelay(true);
                let ka = socket2::TcpKeepalive::new()
                    .with_time(Duration::from_secs(60))
                    .with_interval(Duration::from_secs(10));
                let _ = socket2::SockRef::from(&stream).set_tcp_keepalive(&ka);
                let tls_res = tokio::select! {
                    _ = conn_cancel.cancelled() => return,
                    r = tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)) => r,
                };
                let tls_stream = match tls_res {
                    Ok(Ok(s)) => s,
                    Ok(Err(err)) => {
                        eprintln!("localsend TLS handshake from {peer_addr} failed: {err}");
                        return;
                    }
                    Err(_) => {
                        eprintln!("localsend TLS handshake from {peer_addr} timed out");
                        return;
                    }
                };
                let io = TokioIo::new(tls_stream);
                let svc =
                    service_fn(move |req| handle_request(req, peer_addr.ip(), Arc::clone(&shared)));
                // HTTP/1.1 only (matches official LocalSend): keeps per-IP connection limits effective.
                let conn = hyper::server::conn::http1::Builder::new().serve_connection(io, svc);
                tokio::select! {
                    _ = conn_cancel.cancelled() => {}
                    res = conn => {
                        if let Err(err) = res {
                            eprintln!("localsend HTTP connection from {peer_addr} ended with error: {err}");
                        }
                    }
                }
            });
        }
    });

    Ok(local_addr)
}

type RespBody = BoxBody<Bytes, std::io::Error>;

fn full_body(bytes: impl Into<Bytes>) -> RespBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

fn json_resp<T: serde::Serialize>(status: StatusCode, val: &T) -> Response<RespBody> {
    let body = serde_json::to_vec(val).unwrap_or_default();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(full_body(body))
        .unwrap()
}

fn text_resp(
    status: StatusCode,
    content_type: &'static str,
    msg: impl Into<Bytes>,
) -> Response<RespBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(full_body(msg))
        .unwrap()
}

async fn read_json_body<T: serde::de::DeserializeOwned>(body: Incoming) -> Result<T, StatusCode> {
    let mut out = Vec::new();
    let mut body = body;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| StatusCode::BAD_REQUEST)?;
        if let Ok(data) = frame.into_data() {
            if out.len() + data.len() > SMALL_BODY_LIMIT {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            out.extend_from_slice(&data);
        }
    }
    serde_json::from_slice(&out).map_err(|_| StatusCode::BAD_REQUEST)
}

fn parse_query(query: Option<&str>) -> HashMap<String, String> {
    let Some(q) = query else {
        return HashMap::new();
    };
    url::form_urlencoded::parse(q.as_bytes())
        .into_owned()
        .collect()
}

async fn handle_request(
    req: Request<Incoming>,
    peer_ip: IpAddr,
    shared: Arc<ServerShared>,
) -> std::result::Result<Response<RespBody>, std::convert::Infallible> {
    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    let resp = match (method, path.as_str()) {
        (Method::GET, "/api/localsend/v2/info") | (Method::GET, "/api/localsend/v1/info") => {
            handle_info(&shared)
        }
        (Method::POST, "/api/localsend/v2/register") => {
            handle_register(req, peer_ip, &shared).await
        }
        (Method::POST, "/api/localsend/v2/prepare-upload") => {
            handle_prepare_upload(req, peer_ip, Arc::clone(&shared)).await
        }
        (Method::POST, "/api/localsend/v2/upload") => {
            handle_upload(req, peer_ip, Arc::clone(&shared)).await
        }
        (Method::POST, "/api/localsend/v2/cancel") => handle_cancel(req, peer_ip, &shared).await,
        (Method::GET, "/") => handle_web_index(&shared),
        (Method::GET, "/api/localsend/v2/download") => handle_web_download(req, &shared).await,
        _ => text_resp(StatusCode::NOT_FOUND, "text/plain", "Not Found"),
    };
    Ok(resp)
}

fn handle_info(shared: &ServerShared) -> Response<RespBody> {
    let info = shared.local_info();
    json_resp(
        StatusCode::OK,
        &InfoDto {
            alias: info.alias,
            version: LOCALSEND_VERSION.into(),
            device_model: Some(LocalInfo::device_model()),
            device_type: Some(DeviceType::Desktop),
            fingerprint: info.fingerprint,
            download: info.download,
        },
    )
}

async fn handle_register(
    req: Request<Incoming>,
    peer_ip: IpAddr,
    shared: &ServerShared,
) -> Response<RespBody> {
    let Ok(dto) = read_json_body::<RegisterDto>(req.into_body()).await else {
        return text_resp(StatusCode::BAD_REQUEST, "text/plain", "Invalid JSON");
    };
    if !dto.fingerprint.is_empty()
        && !dto
            .fingerprint
            .eq_ignore_ascii_case(&shared.identity.fingerprint)
    {
        let _ = shared.events.send(ServerEvent::PeerRegistered(Peer {
            fingerprint: dto.fingerprint,
            alias: sanitize_display(&dto.alias),
            device_model: dto.device_model.map(|s| sanitize_display(&s)),
            device_type: dto.device_type,
            ip: peer_ip,
            port: dto.port,
            protocol: dto.protocol,
            last_seen: Instant::now(),
        }));
    }
    handle_info(shared)
}

async fn handle_prepare_upload(
    req: Request<Incoming>,
    peer_ip: IpAddr,
    shared: Arc<ServerShared>,
) -> Response<RespBody> {
    let query = parse_query(req.uri().query());
    let (receive_enabled, quick_save, required_pin) = {
        let s = shared.settings.read().unwrap();
        (s.receive_enabled, s.quick_save, s.pin.clone())
    };
    if !receive_enabled {
        return text_resp(StatusCode::FORBIDDEN, "text/plain", "Receive disabled");
    }
    if let Err((code, msg)) = shared
        .check_pin(peer_ip, query.get("pin").map(String::as_str), &required_pin)
        .await
    {
        return text_resp(code, "text/plain", msg);
    }

    let payload = match read_json_body::<PrepareUploadRequest>(req.into_body()).await {
        Ok(p) => p,
        Err(code) => return text_resp(code, "text/plain", "Invalid prepare-upload payload"),
    };
    if payload.files.is_empty() {
        return text_resp(StatusCode::BAD_REQUEST, "text/plain", "No files");
    }

    // Claim the single receive slot immediately (first reclaiming any abandoned idle session)
    // so concurrent prepare-upload requests get 409 instead of clobbering the pending prompt.
    shared.expire_stale_session().await;
    let session_id = Uuid::new_v4().to_string();
    let sender_alias = sanitize_display(&payload.info.alias);
    let pending_cancel = CancellationToken::new();
    {
        let mut active = shared.active.lock().await;
        if active.is_some() {
            return text_resp(
                StatusCode::CONFLICT,
                "text/plain",
                "Another transfer active",
            );
        }
        *active = Some(SessionSlot::Pending(PendingSession {
            session_id: session_id.clone(),
            sender_ip: peer_ip,
            cancel: pending_cancel.clone(),
        }));
    }
    let mut pending_guard = PendingSessionGuard::new(Arc::clone(&shared), session_id.clone());

    let mut offered_list: Vec<FileDto> = payload.files.values().cloned().collect();
    offered_list.sort_by(|a, b| a.file_name.cmp(&b.file_name));

    let accepted_ids: HashSet<String> = if quick_save {
        payload.files.keys().cloned().collect()
    } else {
        let (tx, rx) = oneshot::channel();
        let _ = shared.events.send(ServerEvent::IncomingOffer {
            session_id: session_id.clone(),
            sender_alias: sender_alias.clone(),
            sender_ip: peer_ip,
            files: offered_list.clone(),
            decision_tx: tx,
        });
        let outcome = tokio::select! {
            biased;
            _ = pending_cancel.cancelled() => {
                // Leave guard armed so drop emits OfferExpired and clears the Pending slot.
                return text_resp(StatusCode::FORBIDDEN, "text/plain", "Cancelled by sender");
            }
            r = tokio::time::timeout(APPROVAL_TIMEOUT, rx) => r,
        };
        match outcome {
            Ok(Ok(PrepareDecision::Accept(ids))) => ids,
            Err(_) => {
                eprintln!(
                    "localsend incoming offer {session_id} from {sender_alias} ({peer_ip}) timed out waiting for approval"
                );
                pending_guard.clear().await;
                let _ = shared.events.send(ServerEvent::OfferExpired {
                    session_id: session_id.clone(),
                });
                return text_resp(StatusCode::FORBIDDEN, "text/plain", "Timed out");
            }
            _ => {
                pending_guard.clear().await;
                return text_resp(StatusCode::FORBIDDEN, "text/plain", "Declined");
            }
        }
    };

    // Separate text-only preview messages (no upload POST needed if preview carries full text)
    // vs real files that require upload tokens.
    let mut tokens_resp: HashMap<String, String> = HashMap::new();
    let mut session_files: HashMap<String, SessionFile> = HashMap::new();
    let mut received_texts: Vec<String> = Vec::new();
    let mut total_bytes: u64 = 0;

    for (fid, fdto) in payload.files {
        if !accepted_ids.contains(&fid) {
            continue;
        }
        if is_text_message(&fdto)
            && let Some(preview) = &fdto.preview
            && (preview.len() as u64 >= fdto.size || fdto.size <= 16 * 1024)
        {
            received_texts.push(preview.clone());
            continue;
        }
        let token = Uuid::new_v4().to_string();
        total_bytes = total_bytes.saturating_add(fdto.size);
        tokens_resp.insert(fid.clone(), token.clone());
        session_files.insert(
            fid,
            SessionFile {
                token,
                dto: fdto,
                status: FileStatus::Pending,
                attempts: 0,
            },
        );
    }

    if tokens_resp.is_empty() {
        pending_guard.clear().await;
        if !received_texts.is_empty() {
            let _ = shared.events.send(ServerEvent::ReceiveFinished {
                saved_paths: Vec::new(),
                received_texts,
                sender_alias,
            });
        }
        return text_resp(StatusCode::NO_CONTENT, "text/plain", "");
    }

    {
        let mut active = shared.active.lock().await;
        if !matches!(
            active.as_ref(),
            Some(SessionSlot::Pending(p)) if p.session_id == session_id
        ) {
            return text_resp(StatusCode::CONFLICT, "text/plain", "Busy");
        }
        *active = Some(SessionSlot::Active(ActiveSession {
            session_id: session_id.clone(),
            sender_ip: peer_ip,
            sender_alias,
            files: session_files,
            saved_paths: Vec::new(),
            received_texts,
            total_bytes,
            received_bytes: Arc::new(AtomicU64::new(0)),
            started_at: Instant::now(),
            last_activity_secs: Arc::new(AtomicU64::new(0)),
            finalizing: Arc::new(AtomicUsize::new(0)),
            cancel: CancellationToken::new(),
        }));
    }
    pending_guard.disarm();

    json_resp(
        StatusCode::OK,
        &PrepareUploadResponse {
            session_id,
            files: tokens_resp,
        },
    )
}

async fn handle_upload(
    req: Request<Incoming>,
    peer_ip: IpAddr,
    shared: Arc<ServerShared>,
) -> Response<RespBody> {
    let query = parse_query(req.uri().query());
    let (Some(session_id), Some(file_id), Some(token)) = (
        query.get("sessionId").cloned(),
        query.get("fileId").cloned(),
        query.get("token").cloned(),
    ) else {
        return text_resp(
            StatusCode::BAD_REQUEST,
            "text/plain",
            "Missing query params",
        );
    };

    let (fdto, cancel, total_bytes, received_bytes, started_at, last_activity_secs, finalizing) = {
        let mut guard = shared.active.lock().await;
        let Some(SessionSlot::Active(sess)) = guard.as_mut() else {
            return text_resp(StatusCode::FORBIDDEN, "text/plain", "Unknown session");
        };
        if sess.session_id != session_id || sess.sender_ip != peer_ip {
            return text_resp(
                StatusCode::FORBIDDEN,
                "text/plain",
                "Invalid session or IP address",
            );
        }
        let Some(entry) = sess.files.get_mut(&file_id) else {
            return text_resp(StatusCode::FORBIDDEN, "text/plain", "Unknown fileId");
        };
        if entry.token != token || entry.status != FileStatus::Pending {
            return text_resp(StatusCode::FORBIDDEN, "text/plain", "Invalid token");
        }
        entry.status = FileStatus::InProgress;
        entry.attempts = entry.attempts.saturating_add(1);
        let fdto = entry.dto.clone();
        sess.touch();
        (
            fdto,
            sess.cancel.clone(),
            sess.total_bytes,
            Arc::clone(&sess.received_bytes),
            sess.started_at,
            Arc::clone(&sess.last_activity_secs),
            Arc::clone(&sess.finalizing),
        )
    };

    let (save_dir, verify_checksums) = {
        let s = shared.settings.read().unwrap();
        (PathBuf::from(&s.save_dir), s.verify_checksums)
    };

    // Long clipboard/text transfers (truncated preview) stay in memory instead of writing a .txt file.
    if is_text_message(&fdto) {
        let mut upload_guard = UploadGuard::new(
            Arc::clone(&shared),
            session_id.clone(),
            "clipboard text".into(),
        );
        let mut body = req.into_body();
        let mut buf = Vec::new();
        while let Some(frame) = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                upload_guard.disarm();
                return text_resp(StatusCode::CONFLICT, "text/plain", "Cancelled");
            }
            f = body.frame() => f,
        } {
            let Ok(frame) = frame else {
                upload_guard.disarm();
                shared
                    .fail_session(&session_id, "Text upload interrupted".into())
                    .await;
                return text_resp(StatusCode::BAD_REQUEST, "text/plain", "Read error");
            };
            if let Ok(chunk) = frame.into_data() {
                if (buf.len() + chunk.len()) as u64 > MAX_TEXT_MESSAGE_BYTES {
                    upload_guard.disarm();
                    shared
                        .fail_session(&session_id, "Text message exceeded size limit".into())
                        .await;
                    return text_resp(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "text/plain",
                        "Text too large",
                    );
                }
                buf.extend_from_slice(&chunk);
            }
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        let mut finished_event = None;
        {
            let mut guard = shared.active.lock().await;
            if let Some(SessionSlot::Active(sess)) = guard.as_mut()
                && sess.session_id == session_id
            {
                sess.touch();
                sess.received_bytes
                    .fetch_add(buf.len() as u64, Ordering::Relaxed);
                if let Some(entry) = sess.files.get_mut(&file_id) {
                    entry.status = FileStatus::Finished;
                }
                sess.received_texts.push(text);
                if sess.is_complete()
                    && let Some(SessionSlot::Active(done)) = guard.take()
                {
                    finished_event = Some(ServerEvent::ReceiveFinished {
                        saved_paths: done.saved_paths,
                        received_texts: done.received_texts,
                        sender_alias: done.sender_alias,
                    });
                }
            }
        }
        upload_guard.disarm();
        if let Some(ev) = finished_event {
            let _ = shared.events.send(ev);
        }
        return text_resp(StatusCode::OK, "text/plain", "OK");
    }

    // Preserve folder hierarchy from protocol v2 relative paths (`Folder/sub/file.ext`),
    // while strictly sanitizing every path component and blocking traversal.
    let rel_parts = sanitize_relative_path(&fdto.file_name);
    let safe_name = rel_parts
        .last()
        .cloned()
        .unwrap_or_else(|| "untitled".into());
    let display_rel = rel_parts.join("/");
    let mut target_dir = save_dir.clone();
    for dir_seg in &rel_parts[..rel_parts.len().saturating_sub(1)] {
        target_dir.push(dir_seg);
    }

    let mut upload_guard =
        UploadGuard::new(Arc::clone(&shared), session_id.clone(), display_rel.clone());

    if let Err(err) = tokio::fs::create_dir_all(&target_dir).await {
        upload_guard.disarm();
        shared
            .fail_session(&session_id, format!("Cannot create save dir: {err}"))
            .await;
        return text_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain",
            format!("Cannot create save dir: {err}"),
        );
    }

    let part_path = target_dir.join(format!(".{safe_name}.{}.part", Uuid::new_v4()));
    let file = match File::create(&part_path).await {
        Ok(f) => f,
        Err(err) => {
            upload_guard.disarm();
            shared
                .fail_session(
                    &session_id,
                    format!("Cannot create file {safe_name}: {err}"),
                )
                .await;
            return text_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "text/plain",
                format!("Cannot create file: {err}"),
            );
        }
    };
    upload_guard.part_path = Some(part_path.clone());

    let write_cap = fdto.size.clamp(4 * 1024, WRITE_BUFFER_BYTES as u64) as usize;
    let mut writer = BufWriter::with_capacity(write_cap, file);
    let expected_sha = verify_checksums
        .then(|| fdto.sha256.as_deref().filter(|s| !s.is_empty()))
        .flatten();
    let mut hasher = expected_sha.is_some().then(Sha256::new);
    let mut file_bytes: u64 = 0;
    let mut last_emit = Instant::now();
    let mut body = req.into_body();

    let stream_res: Result<(), (StatusCode, String)> = async {
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err((StatusCode::CONFLICT, "Cancelled".into())),
                frame = body.frame() => frame,
            };
            let Some(frame) = next else {
                break;
            };
            let frame = frame
                .map_err(|err| (StatusCode::BAD_REQUEST, format!("body read error: {err}")))?;
            if let Ok(chunk) = frame.into_data()
                && !chunk.is_empty()
            {
                let n = chunk.len() as u64;
                file_bytes = file_bytes.saturating_add(n);
                if file_bytes > fdto.size {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        format!("expected {} bytes, received more", fdto.size),
                    ));
                }
                if let Some(h) = hasher.as_mut() {
                    h.update(&chunk);
                }
                writer.write_all(&chunk).await.map_err(|err| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("disk write error: {err}"),
                    )
                })?;
                let total_received = received_bytes.fetch_add(n, Ordering::Relaxed) + n;
                last_activity_secs.store(started_at.elapsed().as_secs(), Ordering::Relaxed);
                if last_emit.elapsed() >= Duration::from_millis(150) {
                    last_emit = Instant::now();
                    let _ = shared.events.send(ServerEvent::ReceiveProgress {
                        file_name: display_rel.clone(),
                        received_bytes: total_received,
                        total_bytes,
                    });
                }
            }
        }
        if file_bytes != fdto.size {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("expected {} bytes, received {file_bytes}", fdto.size),
            ));
        }
        Ok(())
    }
    .await;

    if let Err((code, detail)) = stream_res {
        drop(writer);
        let _ = tokio::fs::remove_file(&part_path).await;
        upload_guard.disarm();
        eprintln!(
            "localsend upload failed for {display_rel} ({file_bytes}/{} bytes): {detail}",
            fdto.size
        );
        if code != StatusCode::CONFLICT {
            shared
                .fail_session(&session_id, format!("Upload interrupted for {display_rel}"))
                .await;
        }
        return text_resp(code, "text/plain", format!("Upload interrupted: {detail}"));
    }

    // Protect flush + file close + rename from idle session expiration on multi-GB files.
    let _finalize_guard = FinalizeGuard::enter(Arc::clone(&finalizing));
    last_activity_secs.store(started_at.elapsed().as_secs(), Ordering::Relaxed);
    if let Err(err) = writer.flush().await {
        drop(writer);
        let _ = tokio::fs::remove_file(&part_path).await;
        upload_guard.disarm();
        eprintln!("localsend flush failed for {display_rel}: {err}");
        shared
            .fail_session(&session_id, format!("Failed to flush {display_rel}: {err}"))
            .await;
        return text_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain",
            format!("Flush failed: {err}"),
        );
    }
    drop(writer);

    if let (Some(expected_sha), Some(hasher)) = (expected_sha, hasher) {
        let actual: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if !actual.eq_ignore_ascii_case(expected_sha) {
            let _ = tokio::fs::remove_file(&part_path).await;
            upload_guard.disarm();
            eprintln!("localsend SHA-256 mismatch for {display_rel}");
            // Allow sender retry up to MAX_UPLOAD_ATTEMPTS (matches official LocalSend).
            let can_retry = {
                let mut guard = shared.active.lock().await;
                if let Some(SessionSlot::Active(sess)) = guard.as_mut()
                    && sess.session_id == session_id
                    && let Some(entry) = sess.files.get_mut(&file_id)
                    && entry.attempts < MAX_UPLOAD_ATTEMPTS
                {
                    entry.status = FileStatus::Pending;
                    sess.received_bytes.fetch_sub(
                        file_bytes.min(sess.received_bytes.load(Ordering::Relaxed)),
                        Ordering::Relaxed,
                    );
                    true
                } else {
                    false
                }
            };
            if !can_retry {
                shared
                    .fail_session(&session_id, format!("SHA-256 mismatch for {display_rel}"))
                    .await;
            }
            return text_resp(
                StatusCode::UNPROCESSABLE_ENTITY,
                "text/plain",
                "Checksum mismatch",
            );
        }
    }

    let final_path = unique_path(&target_dir, &safe_name);
    if let Err(err) = tokio::fs::rename(&part_path, &final_path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        upload_guard.disarm();
        eprintln!("localsend rename failed for {display_rel}: {err}");
        shared
            .fail_session(
                &session_id,
                format!("Failed to finalize {display_rel}: {err}"),
            )
            .await;
        return text_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain",
            format!("Failed to finalize file: {err}"),
        );
    }
    upload_guard.disarm();
    last_activity_secs.store(started_at.elapsed().as_secs(), Ordering::Relaxed);

    let mut finished_event = None;
    {
        let mut guard = shared.active.lock().await;
        if let Some(SessionSlot::Active(sess)) = guard.as_mut()
            && sess.session_id == session_id
        {
            sess.touch();
            if let Some(entry) = sess.files.get_mut(&file_id) {
                entry.status = FileStatus::Finished;
            }
            sess.saved_paths.push(final_path);
            let _ = shared.events.send(ServerEvent::ReceiveProgress {
                file_name: display_rel,
                received_bytes: sess.received_bytes.load(Ordering::Relaxed),
                total_bytes: sess.total_bytes,
            });
            if sess.is_complete()
                && let Some(SessionSlot::Active(done)) = guard.take()
            {
                finished_event = Some(ServerEvent::ReceiveFinished {
                    saved_paths: done.saved_paths,
                    received_texts: done.received_texts,
                    sender_alias: done.sender_alias,
                });
            }
        }
    }
    if let Some(ev) = finished_event {
        let _ = shared.events.send(ev);
    }
    text_resp(StatusCode::OK, "text/plain", "OK")
}

async fn handle_cancel(
    req: Request<Incoming>,
    peer_ip: IpAddr,
    shared: &ServerShared,
) -> Response<RespBody> {
    let query = parse_query(req.uri().query());
    let session_id = query.get("sessionId").cloned();

    // Senders on LocalSend v2.0/2.1/2.2 don't have a sessionId yet while prepare-upload
    // is pending user approval, so accept session-less cancel from the pending sender IP.
    let mut guard = shared.active.lock().await;
    if let Some(SessionSlot::Pending(pending)) = guard.as_ref()
        && pending.sender_ip == peer_ip
        && session_id
            .as_deref()
            .is_none_or(|id| id == pending.session_id)
    {
        pending.cancel.cancel();
        return text_resp(StatusCode::OK, "text/plain", "OK");
    }

    let Some(session_id) = session_id else {
        return text_resp(StatusCode::OK, "text/plain", "OK");
    };

    let matches_active = matches!(
        guard.as_ref(),
        Some(SessionSlot::Active(s)) if s.session_id == session_id && s.sender_ip == peer_ip
    );
    if matches_active && let Some(SessionSlot::Active(sess)) = guard.take() {
        sess.cancel.cancel();
        let _ = shared.events.send(ServerEvent::ReceiveFailed {
            reason: "Cancelled by sender".into(),
        });
    } else {
        drop(guard);
        let _ = shared.events.send(ServerEvent::RemoteSendCancelled {
            peer_ip,
            session_id,
        });
    }
    text_resp(StatusCode::OK, "text/plain", "OK")
}

fn handle_web_index(shared: &ServerShared) -> Response<RespBody> {
    let (enabled, alias) = {
        let s = shared.settings.read().unwrap();
        (s.web_share, s.alias.clone())
    };
    if !enabled {
        return text_resp(StatusCode::FORBIDDEN, "text/plain", "Web Share disabled");
    }
    let files = shared.web_files.read().unwrap().clone();
    let mut items = String::new();
    for f in &files {
        let esc_name = html_escape(&f.name);
        let esc_id = html_escape(&f.id);
        let size_kb = f.size.div_ceil(1024);
        items.push_str(&format!(
            "<li><a href=\"/api/localsend/v2/download?fileId={esc_id}\">{esc_name}</a> ({size_kb} KB)</li>"
        ));
    }
    if items.is_empty() {
        items.push_str("<li>No files queued for sharing.</li>");
    }
    let html = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>{}</title><style>body{{font:16px system-ui;max-width:600px;margin:2rem auto;padding:0 1rem}}li{{margin:.6rem 0}}</style><h2>{} — LocalSend Web Share</h2><ul>{items}</ul>",
        html_escape(&alias),
        html_escape(&alias)
    );
    text_resp(StatusCode::OK, "text/html; charset=utf-8", html)
}

async fn handle_web_download(req: Request<Incoming>, shared: &ServerShared) -> Response<RespBody> {
    if !shared.settings.read().unwrap().web_share {
        return text_resp(StatusCode::FORBIDDEN, "text/plain", "Web Share disabled");
    }
    let query = parse_query(req.uri().query());
    let Some(file_id) = query.get("fileId") else {
        return text_resp(StatusCode::BAD_REQUEST, "text/plain", "Missing fileId");
    };
    let entry = shared
        .web_files
        .read()
        .unwrap()
        .iter()
        .find(|f| &f.id == file_id)
        .cloned();
    let Some(entry) = entry else {
        return text_resp(StatusCode::NOT_FOUND, "text/plain", "File not found");
    };
    let Ok(file) = File::open(&entry.path).await else {
        return text_resp(StatusCode::NOT_FOUND, "text/plain", "File unavailable");
    };
    let stream = ReaderStream::with_capacity(file, 256 * 1024).map_ok(Frame::data);
    let body: RespBody = BodyExt::boxed(StreamBody::new(stream));
    let safe_name = sanitize_filename(&entry.name);
    let mime = mime_guess::from_path(&entry.path)
        .first_or_octet_stream()
        .to_string();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{safe_name}\""),
        )
        .header(header::CONTENT_LENGTH, entry.size.to_string())
        .body(body)
        .unwrap()
}

pub fn is_text_message(file: &FileDto) -> bool {
    (file.file_type == "text" || file.file_type.starts_with("text/"))
        && file.preview.is_some()
        && file.size <= MAX_TEXT_MESSAGE_BYTES
}

fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
