//! LocalSend v2.1 HTTPS server (`hyper` + `tokio-rustls`) + minimal Web Share download endpoints.
use crate::{
    discovery::{LocalInfo, Peer},
    identity::Identity,
    protocol::{
        DeviceType, FileDto, InfoDto, LOCALSEND_VERSION, PrepareUploadRequest,
        PrepareUploadResponse, RegisterDto,
    },
    storage::{Settings, sanitize_display, sanitize_filename, unique_path},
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
use hyper_util::{rt::TokioIo, server::conn::auto::Builder as ConnBuilder};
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
    sync::{Mutex, Semaphore, mpsc, oneshot},
};
use tokio_rustls::TlsAcceptor;
use tokio_util::{io::ReaderStream, sync::CancellationToken};
use uuid::Uuid;

const SMALL_BODY_LIMIT: usize = 2 * 1024 * 1024;
const MAX_TEXT_MESSAGE_BYTES: u64 = 1024 * 1024;
const WRITE_BUFFER_BYTES: usize = 1024 * 1024;
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONCURRENT_CONNS: usize = 32;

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
}

struct ActiveSession {
    session_id: String,
    sender_alias: String,
    tokens: HashMap<String, (String, FileDto)>,
    completed_files: HashSet<String>,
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
    active: Mutex<Option<ActiveSession>>,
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

    pub async fn cancel_active(&self) {
        let mut guard = self.active.lock().await;
        if let Some(session) = guard.take() {
            session.cancel.cancel();
            let _ = self.events.send(ServerEvent::ReceiveFailed {
                reason: "Cancelled".into(),
            });
        }
    }

    /// Clear an active receive session that has gone idle past `SESSION_IDLE_TIMEOUT`
    /// (e.g. sender abandoned after `prepare-upload` without uploading or calling `/cancel`).
    pub async fn expire_stale_session(&self) -> bool {
        let mut guard = self.active.lock().await;
        if guard.as_ref().is_some_and(|s| {
            s.finalizing.load(Ordering::Acquire) == 0 && s.idle_elapsed() >= SESSION_IDLE_TIMEOUT
        }) && let Some(session) = guard.take()
        {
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
        if guard.as_ref().is_some_and(|s| s.session_id == session_id)
            && let Some(session) = guard.take()
        {
            session.cancel.cancel();
            let _ = self.events.send(ServerEvent::ReceiveFailed { reason });
        }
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

    let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
    tokio::spawn(async move {
        loop {
            let accept = tokio::select! {
                _ = cancel.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((stream, peer_addr)) = accept else {
                continue;
            };
            let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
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
                    .with_time(Duration::from_secs(30))
                    .with_interval(Duration::from_secs(15));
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
                let builder = ConnBuilder::new(hyper_util::rt::TokioExecutor::new());
                let conn = builder.serve_connection(io, svc);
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
            handle_prepare_upload(req, peer_ip, &shared).await
        }
        (Method::POST, "/api/localsend/v2/upload") => handle_upload(req, &shared).await,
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
    shared: &ServerShared,
) -> Response<RespBody> {
    let query = parse_query(req.uri().query());
    let (receive_enabled, quick_save, required_pin) = {
        let s = shared.settings.read().unwrap();
        (s.receive_enabled, s.quick_save, s.pin.clone())
    };
    if !receive_enabled {
        return text_resp(StatusCode::FORBIDDEN, "text/plain", "Receive disabled");
    }
    if !required_pin.is_empty() && query.get("pin").map(String::as_str) != Some(&required_pin) {
        return text_resp(StatusCode::UNAUTHORIZED, "text/plain", "Invalid PIN");
    }

    let payload = match read_json_body::<PrepareUploadRequest>(req.into_body()).await {
        Ok(p) => p,
        Err(code) => return text_resp(code, "text/plain", "Invalid prepare-upload payload"),
    };
    if payload.files.is_empty() {
        return text_resp(StatusCode::BAD_REQUEST, "text/plain", "No files");
    }

    // Reserve single active receive slot (first reclaiming any abandoned idle session).
    shared.expire_stale_session().await;
    let session_id = Uuid::new_v4().to_string();
    let sender_alias = sanitize_display(&payload.info.alias);
    {
        let active = shared.active.lock().await;
        if active.is_some() {
            return text_resp(
                StatusCode::CONFLICT,
                "text/plain",
                "Another transfer active",
            );
        }
    }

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
        match tokio::time::timeout(APPROVAL_TIMEOUT, rx).await {
            Ok(Ok(PrepareDecision::Accept(ids))) => ids,
            Err(_) => {
                eprintln!(
                    "localsend incoming offer {session_id} from {sender_alias} ({peer_ip}) timed out waiting for approval"
                );
                let _ = shared.events.send(ServerEvent::OfferExpired {
                    session_id: session_id.clone(),
                });
                return text_resp(StatusCode::FORBIDDEN, "text/plain", "Timed out");
            }
            _ => return text_resp(StatusCode::FORBIDDEN, "text/plain", "Declined"),
        }
    };

    // Separate text-only preview messages (no upload POST needed if preview carries full text)
    // vs real files that require upload tokens.
    let mut tokens_resp: HashMap<String, String> = HashMap::new();
    let mut session_tokens: HashMap<String, (String, FileDto)> = HashMap::new();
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
        session_tokens.insert(fid, (token, fdto));
    }

    if tokens_resp.is_empty() {
        if !received_texts.is_empty() {
            let _ = shared.events.send(ServerEvent::ReceiveFinished {
                saved_paths: Vec::new(),
                received_texts,
                sender_alias,
            });
        }
        return text_resp(StatusCode::NO_CONTENT, "text/plain", "");
    }

    let mut active = shared.active.lock().await;
    if active.is_some() {
        return text_resp(StatusCode::CONFLICT, "text/plain", "Busy");
    }
    *active = Some(ActiveSession {
        session_id: session_id.clone(),
        sender_alias,
        tokens: session_tokens,
        completed_files: HashSet::new(),
        saved_paths: Vec::new(),
        received_texts,
        total_bytes,
        received_bytes: Arc::new(AtomicU64::new(0)),
        started_at: Instant::now(),
        last_activity_secs: Arc::new(AtomicU64::new(0)),
        finalizing: Arc::new(AtomicUsize::new(0)),
        cancel: CancellationToken::new(),
    });

    json_resp(
        StatusCode::OK,
        &PrepareUploadResponse {
            session_id,
            files: tokens_resp,
        },
    )
}

async fn handle_upload(req: Request<Incoming>, shared: &ServerShared) -> Response<RespBody> {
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
        let Some(sess) = guard.as_mut().filter(|s| s.session_id == session_id) else {
            return text_resp(StatusCode::FORBIDDEN, "text/plain", "Unknown session");
        };
        let Some((expected_token, fdto)) = sess.tokens.get(&file_id) else {
            return text_resp(StatusCode::FORBIDDEN, "text/plain", "Unknown fileId");
        };
        if expected_token != &token {
            return text_resp(StatusCode::FORBIDDEN, "text/plain", "Invalid token");
        }
        sess.touch();
        (
            fdto.clone(),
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
        let mut body = req.into_body();
        let mut buf = Vec::new();
        while let Some(frame) = tokio::select! {
            _ = cancel.cancelled() => return text_resp(StatusCode::CONFLICT, "text/plain", "Cancelled"),
            f = body.frame() => f,
        } {
            let Ok(frame) = frame else {
                shared
                    .fail_session(&session_id, "Text upload interrupted".into())
                    .await;
                return text_resp(StatusCode::BAD_REQUEST, "text/plain", "Read error");
            };
            if let Ok(chunk) = frame.into_data() {
                if (buf.len() + chunk.len()) as u64 > MAX_TEXT_MESSAGE_BYTES {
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
            if let Some(sess) = guard.as_mut().filter(|s| s.session_id == session_id) {
                sess.touch();
                sess.received_bytes
                    .fetch_add(buf.len() as u64, Ordering::Relaxed);
                sess.completed_files.insert(file_id);
                sess.received_texts.push(text);
                if sess.completed_files.len() >= sess.tokens.len() {
                    let done = guard.take().unwrap();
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
        return text_resp(StatusCode::OK, "text/plain", "OK");
    }

    if let Err(err) = tokio::fs::create_dir_all(&save_dir).await {
        return text_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain",
            format!("Cannot create save dir: {err}"),
        );
    }

    let safe_name = sanitize_filename(&fdto.file_name);
    let part_path = save_dir.join(format!(".{safe_name}.{}.part", Uuid::new_v4()));
    let file = match File::create(&part_path).await {
        Ok(f) => f,
        Err(err) => {
            return text_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "text/plain",
                format!("Cannot create file: {err}"),
            );
        }
    };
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
                if let Some(h) = hasher.as_mut() {
                    h.update(&chunk);
                }
                writer.write_all(&chunk).await.map_err(|err| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("disk write error: {err}"),
                    )
                })?;
                let n = chunk.len() as u64;
                file_bytes = file_bytes.saturating_add(n);
                let total_received = received_bytes.fetch_add(n, Ordering::Relaxed) + n;
                last_activity_secs.store(started_at.elapsed().as_secs(), Ordering::Relaxed);
                if last_emit.elapsed() >= Duration::from_millis(150) {
                    last_emit = Instant::now();
                    let _ = shared.events.send(ServerEvent::ReceiveProgress {
                        file_name: safe_name.clone(),
                        received_bytes: total_received,
                        total_bytes,
                    });
                }
            }
        }
        Ok(())
    }
    .await;

    if let Err((code, detail)) = stream_res {
        drop(writer);
        let _ = tokio::fs::remove_file(&part_path).await;
        eprintln!(
            "localsend upload failed for {safe_name} ({file_bytes}/{} bytes): {detail}",
            fdto.size
        );
        if code != StatusCode::CONFLICT {
            shared
                .fail_session(&session_id, format!("Upload interrupted for {safe_name}"))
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
        eprintln!("localsend flush failed for {safe_name}: {err}");
        shared
            .fail_session(&session_id, format!("Failed to flush {safe_name}: {err}"))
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
            eprintln!("localsend SHA-256 mismatch for {safe_name}");
            shared
                .fail_session(&session_id, format!("SHA-256 mismatch for {safe_name}"))
                .await;
            return text_resp(StatusCode::BAD_REQUEST, "text/plain", "Checksum mismatch");
        }
    }

    let final_path = unique_path(&save_dir, &safe_name);
    if let Err(err) = tokio::fs::rename(&part_path, &final_path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        eprintln!("localsend rename failed for {safe_name}: {err}");
        shared
            .fail_session(
                &session_id,
                format!("Failed to finalize {safe_name}: {err}"),
            )
            .await;
        return text_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain",
            format!("Failed to finalize file: {err}"),
        );
    }
    last_activity_secs.store(started_at.elapsed().as_secs(), Ordering::Relaxed);

    let mut finished_event = None;
    {
        let mut guard = shared.active.lock().await;
        if let Some(sess) = guard.as_mut().filter(|s| s.session_id == session_id) {
            sess.touch();
            sess.completed_files.insert(file_id);
            sess.saved_paths.push(final_path);
            let _ = shared.events.send(ServerEvent::ReceiveProgress {
                file_name: safe_name,
                received_bytes: sess.received_bytes.load(Ordering::Relaxed),
                total_bytes: sess.total_bytes,
            });
            if sess.completed_files.len() >= sess.tokens.len() {
                let done = guard.take().unwrap();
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
    let Some(session_id) = query.get("sessionId").cloned() else {
        return text_resp(StatusCode::BAD_REQUEST, "text/plain", "Missing sessionId");
    };
    let mut guard = shared.active.lock().await;
    if guard.as_ref().is_some_and(|s| s.session_id == session_id) {
        let sess = guard.take().unwrap();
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
