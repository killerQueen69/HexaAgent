//! Minimal Music Player Daemon (MPD) TCP server for native Home Assistant `media_player` integration.
use super::{
    Message,
    media_player::{LocalPlayer, LocalSnapshot},
    playback::{Action, Media, MediaSession},
};
use crate::audio::{Output, OutputCommand};
use anyhow::{Context, Result};
use std::{
    fmt::Write as _,
    io::{BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Condvar, Mutex, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

const MAX_CLIENTS: usize = 16;
const MAX_UNAUTH_CLIENTS: usize = 4;
const MAX_AUTH_FAILURES: u8 = 5;
#[cfg(not(test))]
const AUTH_FAILURE_DELAY: Duration = Duration::from_millis(250);
#[cfg(test)]
const AUTH_FAILURE_DELAY: Duration = Duration::from_millis(10);
const MAX_LINE_BYTES: usize = 8192;
const MAX_COMMAND_LIST: usize = 32;
const MAX_ARTWORK_BYTES: usize = 1024 * 1024;
const ART_CHUNK_BYTES: usize = 8192;
const AUTH_READ_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

type ArtworkCache = Arc<Mutex<Option<(String, Arc<[u8]>, &'static str)>>>;
type ActiveClients = Arc<Mutex<Vec<(u64, TcpStream)>>>;

#[derive(Clone, Debug, Default)]
pub(super) struct MpdState {
    pub session: MediaSession,
    pub output: Output,
}

pub(super) struct MpdServer {
    bind_ip: IpAddr,
    port: u16,
    password: String,
    wake_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
    clients: ActiveClients,
    listener_thread: Option<thread::JoinHandle<()>>,
}

impl MpdServer {
    pub(super) fn start(
        bind_ip: Option<IpAddr>,
        port: u16,
        password: String,
        state: Arc<RwLock<MpdState>>,
        player: LocalPlayer,
        tx: mpsc::Sender<Message>,
    ) -> Result<Self> {
        let ip = bind_ip.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let bind = SocketAddr::new(ip, port);
        Self::start_on(bind, password, state, player, tx)
    }

    fn start_on(
        bind: SocketAddr,
        password: String,
        state: Arc<RwLock<MpdState>>,
        player: LocalPlayer,
        tx: mpsc::Sender<Message>,
    ) -> Result<Self> {
        anyhow::ensure!(
            !password.is_empty() || bind.ip().is_loopback(),
            "Refusing to start unauthenticated MPD server on non-loopback address {bind}"
        );
        let listener = TcpListener::bind(bind)
            .with_context(|| format!("Could not bind MPD media server on {bind}"))?;
        let local = listener.local_addr()?;
        let wake_addr = match local {
            SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v4.port())
            }
            SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), v6.port())
            }
            other => other,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let active = Arc::new(AtomicUsize::new(0));
        let unauth_active = Arc::new(AtomicUsize::new(0));
        let clients: ActiveClients = Arc::new(Mutex::new(Vec::new()));
        let artwork_cache: ArtworkCache = Arc::new(Mutex::new(None));
        let worker_stop = Arc::clone(&stop);
        let worker_done = Arc::clone(&done);
        let worker_clients = Arc::clone(&clients);
        let worker_password = Arc::new(password.clone());
        let listener_thread =
            thread::Builder::new()
                .name("mpd-server".into())
                .spawn(move || {
                    struct DoneGuard(Arc<(Mutex<bool>, Condvar)>);
                    impl Drop for DoneGuard {
                        fn drop(&mut self) {
                            let (lock, cvar) = &*self.0;
                            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
                            cvar.notify_all();
                        }
                    }
                    let _done_guard = DoneGuard(worker_done);
                    let mut next_client_id = 0u64;
                    for stream in listener.incoming() {
                        if worker_stop.load(Ordering::Acquire) {
                            break;
                        }
                        let Ok(stream) = stream else {
                            continue;
                        };
                        if let Ok(peer) = stream.peer_addr()
                            && !is_local_peer(peer.ip())
                        {
                            continue;
                        }
                        if active.fetch_add(1, Ordering::AcqRel) >= MAX_CLIENTS {
                            active.fetch_sub(1, Ordering::AcqRel);
                            continue;
                        }
                        let needs_auth = !worker_password.is_empty();
                        if needs_auth
                            && unauth_active.fetch_add(1, Ordering::AcqRel) >= MAX_UNAUTH_CLIENTS
                        {
                            unauth_active.fetch_sub(1, Ordering::AcqRel);
                            active.fetch_sub(1, Ordering::AcqRel);
                            continue;
                        }
                        let Ok(shutdown_handle) = stream.try_clone() else {
                            if needs_auth {
                                unauth_active.fetch_sub(1, Ordering::AcqRel);
                            }
                            active.fetch_sub(1, Ordering::AcqRel);
                            continue;
                        };
                        next_client_id = next_client_id.wrapping_add(1);
                        let client_id = next_client_id;
                        worker_clients
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((client_id, shutdown_handle));
                        let client_stop = Arc::clone(&worker_stop);
                        let client_active = Arc::clone(&active);
                        let client_unauth = needs_auth.then(|| Arc::clone(&unauth_active));
                        let client_registry = Arc::clone(&worker_clients);
                        let client_password = Arc::clone(&worker_password);
                        let client_state = Arc::clone(&state);
                        let client_player = player.clone();
                        let client_art = Arc::clone(&artwork_cache);
                        let client_tx = tx.clone();
                        let spawned =
                            thread::Builder::new()
                                .name("mpd-client".into())
                                .spawn(move || {
                                    let _guard = ActiveGuard(client_active);
                                    let _client_guard = ClientGuard {
                                        id: client_id,
                                        clients: client_registry,
                                    };
                                    let unauth_guard = client_unauth.map(ActiveGuard);
                                    let _ = handle_client(
                                        stream,
                                        &client_stop,
                                        &client_password,
                                        unauth_guard,
                                        &client_state,
                                        &client_player,
                                        &client_art,
                                        &client_tx,
                                    );
                                });
                        if spawned.is_err() {
                            worker_clients
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .retain(|(id, _)| *id != client_id);
                            if needs_auth {
                                unauth_active.fetch_sub(1, Ordering::AcqRel);
                            }
                            active.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                })?;
        Ok(Self {
            bind_ip: bind.ip(),
            port: local.port(),
            password,
            wake_addr,
            stop,
            done,
            clients,
            listener_thread: Some(listener_thread),
        })
    }

    pub(super) fn matches(&self, bind_ip: Option<IpAddr>, port: u16, password: &str) -> bool {
        let expected_ip = bind_ip.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        self.bind_ip == expected_ip && self.port == port && self.password == password
    }

    #[cfg(test)]
    pub(super) fn port(&self) -> u16 {
        self.port
    }
}

fn is_local_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_local_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_local_ipv4(mapped);
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback() || (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

fn is_local_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, ..] = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || (a == 100 && (64..=127).contains(&b))
}

impl Drop for MpdServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Disconnect all currently active clients immediately so they don't linger on shutdown.
        let active = std::mem::take(&mut *self.clients.lock().unwrap_or_else(|e| e.into_inner()));
        for (_, stream) in active {
            let _ = stream.shutdown(Shutdown::Both);
        }
        // Unblock `listener.incoming()` immediately without busy-polling.
        let _ = TcpStream::connect_timeout(&self.wake_addr, Duration::from_millis(50));
        let (lock, cvar) = &*self.done;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = cvar
            .wait_timeout_while(guard, Duration::from_millis(250), |done| !*done)
            .unwrap_or_else(|e| e.into_inner());
        if *guard && let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }
        // Drain any late-registered clients accepted right before exit.
        let late = std::mem::take(&mut *self.clients.lock().unwrap_or_else(|e| e.into_inner()));
        for (_, stream) in late {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ClientGuard {
    id: u64,
    clients: ActiveClients,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(id, _)| *id != self.id);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListMode {
    None,
    Plain,
    Ok,
}

#[allow(clippy::too_many_arguments)]
fn handle_client(
    mut stream: TcpStream,
    stop: &AtomicBool,
    password: &str,
    mut unauth_guard: Option<ActiveGuard>,
    state: &RwLock<MpdState>,
    player: &LocalPlayer,
    artwork_cache: &ArtworkCache,
    tx: &mpsc::Sender<Message>,
) -> Result<()> {
    let mut authed = password.is_empty();
    let initial_timeout = if authed {
        READ_TIMEOUT
    } else {
        AUTH_READ_TIMEOUT
    };
    stream.set_read_timeout(Some(initial_timeout))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    stream.write_all(b"OK MPD 0.23.5\n")?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut failed_auth: u8 = 0;
    let mut list_mode = ListMode::None;
    let mut queued: Vec<String> = Vec::new();

    while !stop.load(Ordering::Acquire) {
        let Some(line) = read_bounded_line(&mut reader)? else {
            break;
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match line {
            "command_list_begin" if list_mode == ListMode::None => {
                list_mode = ListMode::Plain;
                queued.clear();
                continue;
            }
            "command_list_ok_begin" if list_mode == ListMode::None => {
                list_mode = ListMode::Ok;
                queued.clear();
                continue;
            }
            "command_list_end" if list_mode != ListMode::None => {
                let mode = std::mem::replace(&mut list_mode, ListMode::None);
                let commands = std::mem::take(&mut queued);
                let mut reply = Vec::new();
                let mut close = false;
                let mut failed = false;
                for (index, cmd_line) in commands.iter().enumerate() {
                    let was_authed = authed;
                    match dispatch(
                        cmd_line,
                        password,
                        &mut authed,
                        &mut failed_auth,
                        state,
                        player,
                        artwork_cache,
                        tx,
                    ) {
                        Reply::Ok(body) => {
                            if !was_authed && authed {
                                unauth_guard.take();
                                let _ = reader.get_ref().set_read_timeout(Some(READ_TIMEOUT));
                            }
                            reply.extend_from_slice(&body);
                            if mode == ListMode::Ok {
                                reply.extend_from_slice(b"list_OK\n");
                            }
                        }
                        Reply::Close => {
                            close = true;
                            break;
                        }
                        Reply::Ack { code, cmd, msg } => {
                            let _ = writeln!(reply, "ACK [{code}@{index}] {{{cmd}}} {msg}");
                            failed = true;
                            if failed_auth >= MAX_AUTH_FAILURES {
                                close = true;
                            }
                            break;
                        }
                    }
                }
                if !failed && !close {
                    reply.extend_from_slice(b"OK\n");
                }
                if !reply.is_empty() {
                    stream.write_all(&reply)?;
                    stream.flush()?;
                }
                if close {
                    break;
                }
                continue;
            }
            _ if list_mode != ListMode::None => {
                if queued.len() >= MAX_COMMAND_LIST {
                    list_mode = ListMode::None;
                    queued.clear();
                    stream.write_all(b"ACK [2@0] {} command list too long\n")?;
                    stream.flush()?;
                    continue;
                }
                queued.push(line.to_owned());
                continue;
            }
            _ => {}
        }

        let was_authed = authed;
        match dispatch(
            line,
            password,
            &mut authed,
            &mut failed_auth,
            state,
            player,
            artwork_cache,
            tx,
        ) {
            Reply::Ok(mut body) => {
                if !was_authed && authed {
                    unauth_guard.take();
                    let _ = reader.get_ref().set_read_timeout(Some(READ_TIMEOUT));
                }
                body.extend_from_slice(b"OK\n");
                stream.write_all(&body)?;
                stream.flush()?;
            }
            Reply::Close => break,
            Reply::Ack { code, cmd, msg } => {
                let reply = format!("ACK [{code}@0] {{{cmd}}} {msg}\n");
                stream.write_all(reply.as_bytes())?;
                stream.flush()?;
                if failed_auth >= MAX_AUTH_FAILURES {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn read_bounded_line(reader: &mut BufReader<TcpStream>) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let n = reader
        .by_ref()
        .take((MAX_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    anyhow::ensure!(buf.len() <= MAX_LINE_BYTES, "MPD command line too long");
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

enum Reply {
    Ok(Vec<u8>),
    Close,
    Ack { code: u32, cmd: String, msg: String },
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    line: &str,
    expected_password: &str,
    authed: &mut bool,
    failed_auth: &mut u8,
    state: &RwLock<MpdState>,
    player: &LocalPlayer,
    artwork_cache: &ArtworkCache,
    tx: &mpsc::Sender<Message>,
) -> Reply {
    let (cmd, rest) = match line.split_once(char::is_whitespace) {
        Some((c, r)) => (c, r.trim()),
        None => (line, ""),
    };
    let args = split_mpd_args(rest);
    let arg = args.first().map(String::as_str).unwrap_or("");

    if cmd == "close" {
        return Reply::Close;
    }
    if cmd == "ping" {
        return Reply::Ok(Vec::new());
    }
    if cmd == "password" {
        if constant_time_eq(arg.as_bytes(), expected_password.as_bytes()) {
            *authed = true;
            *failed_auth = 0;
            return Reply::Ok(Vec::new());
        }
        *failed_auth = failed_auth.saturating_add(1);
        thread::sleep(AUTH_FAILURE_DELAY);
        return Reply::Ack {
            code: 3,
            cmd: "password".into(),
            msg: "incorrect password".into(),
        };
    }
    if !*authed {
        return Reply::Ack {
            code: 4,
            cmd: cmd.into(),
            msg: format!("you don't have permission for \"{cmd}\""),
        };
    }

    match cmd {
        "status" => {
            let guard = state.read().unwrap_or_else(|e| e.into_inner());
            let local = player.snapshot();
            Reply::Ok(format_status(&guard, &local).into_bytes())
        }
        "currentsong" => {
            let local = player.snapshot();
            if local.active {
                Reply::Ok(format_local_currentsong(&local).into_bytes())
            } else {
                let guard = state.read().unwrap_or_else(|e| e.into_inner());
                Reply::Ok(format_currentsong(&guard.session).into_bytes())
            }
        }
        "playlistinfo" => {
            let mut out = String::new();
            for (pos, id, uri, title) in player.playlist_info() {
                let _ = writeln!(out, "file: {}", sanitize_value(&uri));
                let _ = writeln!(out, "Title: {}", sanitize_value(&title));
                out.push_str("Name: HexaAgent\n");
                let _ = writeln!(out, "Pos: {pos}");
                let _ = writeln!(out, "Id: {id}");
            }
            Reply::Ok(out.into_bytes())
        }
        "readpicture" | "albumart" => {
            let Some(offset) = args.get(1).and_then(|s| s.parse::<usize>().ok()) else {
                return Reply::Ack {
                    code: 2,
                    cmd: cmd.into(),
                    msg: "invalid offset".into(),
                };
            };
            if player.snapshot().active {
                return Reply::Ack {
                    code: 50,
                    cmd: cmd.into(),
                    msg: "No file exists".into(),
                };
            }
            let artwork_url = {
                let guard = state.read().unwrap_or_else(|e| e.into_inner());
                guard.session.artwork_url.clone()
            };
            let Some(url) = artwork_url else {
                return Reply::Ack {
                    code: 50,
                    cmd: cmd.into(),
                    msg: "No file exists".into(),
                };
            };
            let Some((bytes, mime)) = load_artwork(artwork_cache, &url) else {
                return Reply::Ack {
                    code: 50,
                    cmd: cmd.into(),
                    msg: "No file exists".into(),
                };
            };
            if offset > bytes.len() {
                return Reply::Ack {
                    code: 2,
                    cmd: cmd.into(),
                    msg: "offset out of range".into(),
                };
            }
            let end = (offset + ART_CHUNK_BYTES).min(bytes.len());
            let chunk = &bytes[offset..end];
            let mut out = Vec::with_capacity(64 + chunk.len());
            let _ = writeln!(out, "size: {}", bytes.len());
            if cmd == "readpicture" {
                let _ = writeln!(out, "type: {mime}");
            }
            if !chunk.is_empty() {
                let _ = writeln!(out, "binary: {}", chunk.len());
                out.extend_from_slice(chunk);
                out.push(b'\n');
            }
            Reply::Ok(out)
        }
        "outputs" => {
            Reply::Ok(b"outputid: 0\noutputname: System Audio\noutputenabled: 1\n".to_vec())
        }
        "listplaylists" => Reply::Ok(Vec::new()),
        "commands" => Reply::Ok(
            [
                "status",
                "currentsong",
                "playlistinfo",
                "readpicture",
                "albumart",
                "clear",
                "add",
                "addid",
                "delete",
                "deleteid",
                "play",
                "playid",
                "pause",
                "stop",
                "next",
                "previous",
                "repeat",
                "random",
                "single",
                "consume",
                "setvol",
                "outputs",
                "listplaylists",
                "ping",
                "close",
                "password",
            ]
            .iter()
            .map(|name| format!("command: {name}\n"))
            .collect::<String>()
            .into_bytes(),
        ),
        "clear" => {
            player.clear();
            Reply::Ok(Vec::new())
        }
        "add" => match player.add(arg) {
            Ok(_) => Reply::Ok(Vec::new()),
            Err(error) => Reply::Ack {
                code: 2,
                cmd: "add".into(),
                msg: sanitize_value(&error.to_string()),
            },
        },
        "addid" => {
            let pos = match args.get(1) {
                None => None,
                Some(raw) => match raw.parse::<usize>() {
                    Ok(p) => Some(p),
                    Err(_) => {
                        return Reply::Ack {
                            code: 2,
                            cmd: "addid".into(),
                            msg: "invalid position".into(),
                        };
                    }
                },
            };
            match player.add_at(arg, pos) {
                Ok(id) => Reply::Ok(format!("Id: {id}\n").into_bytes()),
                Err(error) => Reply::Ack {
                    code: 2,
                    cmd: "addid".into(),
                    msg: sanitize_value(&error.to_string()),
                },
            }
        }
        "delete" => match arg.parse::<usize>() {
            Ok(pos) => match player.delete(pos) {
                Ok(()) => Reply::Ok(Vec::new()),
                Err(error) => Reply::Ack {
                    code: 2,
                    cmd: "delete".into(),
                    msg: sanitize_value(&error.to_string()),
                },
            },
            Err(_) => Reply::Ack {
                code: 2,
                cmd: "delete".into(),
                msg: "invalid position".into(),
            },
        },
        "deleteid" => match arg.parse::<u32>() {
            Ok(id) => match player.delete_id(id) {
                Ok(()) => Reply::Ok(Vec::new()),
                Err(error) => Reply::Ack {
                    code: 50,
                    cmd: "deleteid".into(),
                    msg: sanitize_value(&error.to_string()),
                },
            },
            Err(_) => Reply::Ack {
                code: 2,
                cmd: "deleteid".into(),
                msg: "invalid song id".into(),
            },
        },
        "play" => {
            let pos = if arg.is_empty() {
                None
            } else {
                match arg.parse::<usize>() {
                    Ok(p) => Some(p),
                    Err(_) => {
                        return Reply::Ack {
                            code: 2,
                            cmd: "play".into(),
                            msg: "invalid song index".into(),
                        };
                    }
                }
            };
            match player.play(pos) {
                Ok(true) => Reply::Ok(Vec::new()),
                Ok(false) => {
                    let _ = tx.send(Message::MpdAction(Action::Media(Media::Play)));
                    Reply::Ok(Vec::new())
                }
                Err(error) => Reply::Ack {
                    code: 2,
                    cmd: "play".into(),
                    msg: sanitize_value(&error.to_string()),
                },
            }
        }
        "playid" => {
            let id = if arg.is_empty() {
                None
            } else {
                match arg.parse::<u32>() {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return Reply::Ack {
                            code: 2,
                            cmd: "playid".into(),
                            msg: "invalid song id".into(),
                        };
                    }
                }
            };
            match player.play_id(id) {
                Ok(true) => Reply::Ok(Vec::new()),
                Ok(false) => {
                    let _ = tx.send(Message::MpdAction(Action::Media(Media::Play)));
                    Reply::Ok(Vec::new())
                }
                Err(error) => Reply::Ack {
                    code: 50,
                    cmd: "playid".into(),
                    msg: sanitize_value(&error.to_string()),
                },
            }
        }
        "pause" => {
            let local_mode = match arg {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            };
            if !player.pause(local_mode) {
                let action = match arg {
                    "1" => Media::Pause,
                    "0" => Media::Play,
                    _ => Media::PlayPause,
                };
                let _ = tx.send(Message::MpdAction(Action::Media(action)));
            }
            Reply::Ok(Vec::new())
        }
        "stop" => {
            if !player.stop() {
                let _ = tx.send(Message::MpdAction(Action::Media(Media::Stop)));
            }
            Reply::Ok(Vec::new())
        }
        "next" => {
            if !player.next() {
                let _ = tx.send(Message::MpdAction(Action::Media(Media::Next)));
            }
            Reply::Ok(Vec::new())
        }
        "previous" => {
            if !player.previous() {
                let _ = tx.send(Message::MpdAction(Action::Media(Media::Previous)));
            }
            Reply::Ok(Vec::new())
        }
        "repeat" | "random" | "single" | "consume" => {
            let on = match arg {
                "1" => true,
                "0" => false,
                _ => {
                    return Reply::Ack {
                        code: 2,
                        cmd: cmd.into(),
                        msg: "boolean (0/1) expected".into(),
                    };
                }
            };
            match cmd {
                "repeat" => player.set_repeat(on),
                "random" => player.set_random(on),
                "single" => player.set_single(on),
                "consume" => player.set_consume(on),
                _ => {}
            }
            Reply::Ok(Vec::new())
        }
        "setvol" => match arg.parse::<u32>() {
            Ok(vol) if vol <= 100 => {
                let _ = tx.send(Message::MpdAction(Action::Output(OutputCommand::Volume(
                    vol as f32 / 100.0,
                ))));
                Reply::Ok(Vec::new())
            }
            _ => Reply::Ack {
                code: 2,
                cmd: "setvol".into(),
                msg: "invalid volume".into(),
            },
        },
        _ => Reply::Ack {
            code: 5,
            cmd: String::new(),
            msg: format!("unknown command \"{cmd}\""),
        },
    }
}

fn load_artwork(cache: &ArtworkCache, url: &str) -> Option<(Arc<[u8]>, &'static str)> {
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_url, bytes, mime)) = guard.as_ref()
            && cached_url == url
        {
            return Some((Arc::clone(bytes), *mime));
        }
    }
    let bytes = fetch_artwork_bytes(url)?;
    let mime = detect_image_mime(&bytes)?;
    let shared: Arc<[u8]> = Arc::from(bytes);
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((url.to_owned(), Arc::clone(&shared), mime));
    Some((shared, mime))
}

fn fetch_artwork_bytes(raw: &str) -> Option<Vec<u8>> {
    let parsed = url::Url::parse(raw).ok()?;
    match parsed.scheme() {
        "https" | "http" => {
            let response = crate::home_assistant::http_client()
                .ok()?
                .get(parsed.as_str())
                .call()
                .ok()?;
            if !(200..300).contains(&response.status()) {
                return None;
            }
            let mut bytes = Vec::new();
            response
                .into_reader()
                .take((MAX_ARTWORK_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .ok()?;
            (!bytes.is_empty() && bytes.len() <= MAX_ARTWORK_BYTES).then_some(bytes)
        }
        "file" => {
            let path = parsed.to_file_path().ok()?;
            let file = std::fs::File::open(path).ok()?;
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            let mut bytes = Vec::new();
            file.take((MAX_ARTWORK_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .ok()?;
            (!bytes.is_empty() && bytes.len() <= MAX_ARTWORK_BYTES).then_some(bytes)
        }
        _ => None,
    }
}

fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

fn format_status(state: &MpdState, local: &LocalSnapshot) -> String {
    let volume = match (state.output.muted, state.output.volume) {
        (Some(true), _) => 0,
        (_, Some(v)) => v.min(100) as i32,
        _ => -1,
    };
    let repeat = u8::from(local.repeat);
    let random = u8::from(local.random);
    let single = u8::from(local.single);
    let consume = u8::from(local.consume);
    if local.active {
        let mpd_state = match local.state {
            "playing" => "play",
            "paused" => "pause",
            _ => "stop",
        };
        let playlist_len = local.playlist_len.max(1);
        let mut out = format!(
            "volume: {volume}\nrepeat: {repeat}\nrandom: {random}\nsingle: {single}\nconsume: {consume}\nplaylistlength: {playlist_len}\nstate: {mpd_state}\n"
        );
        let song = local.song_pos.unwrap_or(0);
        let song_id = local.song_id.unwrap_or(1);
        let _ = writeln!(out, "song: {song}\nsongid: {song_id}");
        if let Some(pos) = local.elapsed {
            let _ = writeln!(out, "elapsed: {pos}.000");
        }
        if let Some(dur) = local.duration {
            let _ = writeln!(out, "duration: {dur}.000");
            let pos = local.elapsed.unwrap_or(0);
            let _ = writeln!(out, "time: {pos}:{dur}");
        }
        return out;
    }
    let mpd_state = match state.session.state {
        "playing" => "play",
        "paused" => "pause",
        _ => "stop",
    };
    let playlist_len = if mpd_state != "stop" {
        1
    } else {
        local.playlist_len
    };
    let mut out = format!(
        "volume: {volume}\nrepeat: {repeat}\nrandom: {random}\nsingle: {single}\nconsume: {consume}\nplaylistlength: {playlist_len}\nstate: {mpd_state}\n"
    );
    if mpd_state != "stop" {
        out.push_str("song: 0\nsongid: 1\n");
        if let Some(pos) = state.session.position {
            let _ = writeln!(out, "elapsed: {pos}.000");
        }
        if let Some(dur) = state.session.duration {
            let _ = writeln!(out, "duration: {dur}.000");
            let pos = state.session.position.unwrap_or(0);
            let _ = writeln!(out, "time: {pos}:{dur}");
        }
    }
    out
}

fn format_local_currentsong(local: &LocalSnapshot) -> String {
    let mut out = String::new();
    let file = local
        .uri
        .as_deref()
        .map(sanitize_value)
        .unwrap_or_else(|| "hexa-agent".into());
    let _ = writeln!(out, "file: {file}");
    if let Some(title) = &local.title {
        let _ = writeln!(out, "Title: {}", sanitize_value(title));
    }
    out.push_str("Name: HexaAgent\n");
    if let Some(dur) = local.duration {
        let _ = writeln!(out, "Time: {dur}");
        let _ = writeln!(out, "duration: {dur}.000");
    }
    let pos = local.song_pos.unwrap_or(0);
    let id = local.song_id.unwrap_or(1);
    let _ = writeln!(out, "Pos: {pos}\nId: {id}");
    out
}

fn format_currentsong(session: &MediaSession) -> String {
    if session.state == "idle" {
        return String::new();
    }
    let mut out = String::new();
    // Unique per track so Home Assistant refreshes album art whenever the track changes.
    let mut uri_parts = Vec::new();
    if let Some(app) = &session.app {
        uri_parts.push(app.as_str());
    }
    if let Some(title) = &session.title {
        uri_parts.push(title.as_str());
    }
    if let Some(artist) = &session.artist {
        uri_parts.push(artist.as_str());
    }
    let file = if uri_parts.is_empty() {
        "desktop".to_owned()
    } else {
        sanitize_value(&uri_parts.join("/"))
    };
    let _ = writeln!(out, "file: {file}");
    if let Some(title) = &session.title {
        let _ = writeln!(out, "Title: {}", sanitize_value(title));
    }
    if let Some(artist) = &session.artist {
        let _ = writeln!(out, "Artist: {}", sanitize_value(artist));
    }
    if let Some(album) = &session.album {
        let _ = writeln!(out, "Album: {}", sanitize_value(album));
    }
    if let Some(app) = &session.app {
        let _ = writeln!(out, "Name: {}", sanitize_value(app));
    }
    if let Some(dur) = session.duration {
        let _ = writeln!(out, "Time: {dur}");
        let _ = writeln!(out, "duration: {dur}.000");
    }
    out.push_str("Pos: 0\nId: 1\n");
    out
}

fn sanitize_value(raw: &str) -> String {
    raw.chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect()
}

fn split_mpd_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut chars = raw.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let mut arg = String::new();
        if ch == '"' {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '"' {
                    break;
                }
                if c == '\\'
                    && let Some(next) = chars.next()
                {
                    arg.push(next);
                } else {
                    arg.push(c);
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                arg.push(c);
                chars.next();
            }
        }
        args.push(arg);
    }
    args
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

/// Generates a 128-bit hex password using the OS CSPRNG with zero extra dependencies.
pub(crate) fn generate_password() -> Result<String> {
    let mut bytes = [0u8; 16];
    fill_os_random(&mut bytes)?;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

#[cfg(unix)]
fn fill_os_random(buf: &mut [u8]) -> Result<()> {
    let mut file = std::fs::File::open("/dev/urandom").context("Could not open /dev/urandom")?;
    file.read_exact(buf)
        .context("Could not read random bytes from /dev/urandom")
}

#[cfg(windows)]
fn fill_os_random(buf: &mut [u8]) -> Result<()> {
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut std::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }

    // SAFETY: `buf` is a valid writable byte slice and `BCRYPT_USE_SYSTEM_PREFERRED_RNG` uses the OS CSPRNG.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    anyhow::ensure!(status == 0, "BCryptGenRandom failed with status {status}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_response(reader: &mut BufReader<TcpStream>) -> Result<String> {
        let mut out = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            anyhow::ensure!(n > 0, "unexpected EOF");
            let done = line == "OK\n" || line.starts_with("ACK ");
            out.push_str(&line);
            if done {
                return Ok(out);
            }
        }
    }

    fn read_binary_response(
        reader: &mut BufReader<TcpStream>,
    ) -> Result<(usize, Option<String>, Vec<u8>)> {
        let mut size = 0usize;
        let mut mime = None;
        let mut binary = Vec::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            anyhow::ensure!(n > 0, "unexpected EOF");
            if let Some(v) = line.strip_prefix("size: ") {
                size = v.trim().parse()?;
            } else if let Some(v) = line.strip_prefix("type: ") {
                mime = Some(v.trim().to_owned());
            } else if let Some(v) = line.strip_prefix("binary: ") {
                let len: usize = v.trim().parse()?;
                let mut chunk = vec![0u8; len];
                reader.read_exact(&mut chunk)?;
                let mut nl = [0u8; 1];
                reader.read_exact(&mut nl)?;
                assert_eq!(nl[0], b'\n');
                binary = chunk;
            } else if line == "OK\n" {
                return Ok((size, mime, binary));
            } else if line.starts_with("ACK ") {
                anyhow::bail!("unexpected ACK: {line}");
            }
        }
    }

    #[test]
    fn mpd_server_authenticates_reports_metadata_artwork_and_dispatches_commands() -> Result<()> {
        // Create a >8192-byte synthetic PNG file to verify multi-chunk `readpicture` and `albumart`.
        let mut fake_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        fake_png.extend((0..10_000).map(|i| (i % 251) as u8));
        let art_path = std::env::temp_dir().join(format!(
            "hexa-mpd-art-{}-{}.png",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        std::fs::write(&art_path, &fake_png)?;
        let art_url = url::Url::from_file_path(&art_path).unwrap().to_string();

        let state = Arc::new(RwLock::new(MpdState {
            session: MediaSession {
                state: "playing",
                title: Some("Line1\nInjected".into()),
                artist: Some("Artist".into()),
                album: Some("Album".into()),
                app: Some("Spotify".into()),
                duration: Some(200),
                position: Some(45),
                artwork_url: Some(art_url),
            },
            output: Output {
                volume: Some(68),
                muted: Some(false),
            },
        }));
        let (tx, rx) = mpsc::channel();
        let player = LocalPlayer::new(crate::home_assistant::Settings::default(), tx.clone());
        let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let server = MpdServer::start_on(bind, "secret123".into(), state, player.clone(), tx)?;

        let result = (|| -> Result<()> {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port()))?;
            stream.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut reader = BufReader::new(stream.try_clone()?);

            let mut greeting = String::new();
            reader.read_line(&mut greeting)?;
            assert!(greeting.starts_with("OK MPD "));

            // Unauthenticated commands must be rejected.
            stream.write_all(b"status\n")?;
            assert!(read_response(&mut reader)?.starts_with("ACK [4@0] {status}"));

            // Wrong password rejected.
            stream.write_all(b"password wrong\n")?;
            assert!(read_response(&mut reader)?.starts_with("ACK [3@0] {password}"));

            // Valid password accepted (including MPD quoted form).
            stream.write_all(b"password \"secret123\"\n")?;
            assert_eq!(read_response(&mut reader)?, "OK\n");

            // Command list with `status` and `currentsong`.
            stream.write_all(b"command_list_ok_begin\nstatus\ncurrentsong\ncommand_list_end\n")?;
            let combined = read_response(&mut reader)?;
            assert!(combined.contains("state: play\n"));
            assert!(combined.contains("volume: 68\n"));
            assert!(combined.contains("file: Spotify/Line1 Injected/Artist\n"));
            assert!(combined.contains("Title: Line1 Injected\n"));
            assert!(combined.contains("Artist: Artist\n"));
            assert!(combined.contains("Name: Spotify\n"));
            assert!(combined.contains("list_OK\n"));

            // Multi-chunk `readpicture` returns exact image bytes + MIME type.
            let mut reassembled = Vec::new();
            let mut offset = 0usize;
            loop {
                writeln!(
                    stream,
                    "readpicture \"Spotify/Line1 Injected/Artist\" {offset}"
                )?;
                let (size, mime, chunk) = read_binary_response(&mut reader)?;
                assert_eq!(size, fake_png.len());
                assert_eq!(mime.as_deref(), Some("image/png"));
                reassembled.extend_from_slice(&chunk);
                offset += chunk.len();
                if offset >= size || chunk.is_empty() {
                    break;
                }
            }
            assert_eq!(reassembled, fake_png);

            // Controls dispatch through the agent channel.
            for (cmd, expected) in [
                ("pause 1\n", Action::Media(Media::Pause)),
                ("pause 0\n", Action::Media(Media::Play)),
                ("next\n", Action::Media(Media::Next)),
                ("previous\n", Action::Media(Media::Previous)),
                ("stop\n", Action::Media(Media::Stop)),
                ("setvol 50\n", Action::Output(OutputCommand::Volume(0.5))),
            ] {
                stream.write_all(cmd.as_bytes())?;
                assert_eq!(read_response(&mut reader)?, "OK\n");
                let msg = rx.recv_timeout(Duration::from_secs(2))?;
                assert!(matches!(msg, Message::MpdAction(action) if action == expected));
            }

            // Invalid volume rejected.
            stream.write_all(b"setvol 150\n")?;
            assert!(read_response(&mut reader)?.starts_with("ACK [2@0] {setvol}"));

            stream.write_all(b"close\n")?;
            Ok(())
        })();
        drop(server);
        player.shutdown();
        let _ = std::fs::remove_file(&art_path);
        result?;

        let pw = generate_password()?;
        assert_eq!(pw.len(), 32);
        assert!(pw.bytes().all(|b| b.is_ascii_hexdigit()));
        Ok(())
    }

    #[test]
    fn mpd_server_plays_queued_audio_url_and_controls_local_playback() -> Result<()> {
        // Serve a short silent WAV over HTTP, simulating a Home Assistant TTS/alert URL.
        let wav = super::super::media_player::tests::silent_wav(600);
        let http = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let http_port = http.local_addr()?.port();
        let http_stop = Arc::new(AtomicBool::new(false));
        let http_hits = Arc::new(AtomicUsize::new(0));
        let wav_bytes = wav.clone();
        let stop_flag = Arc::clone(&http_stop);
        let hits_flag = Arc::clone(&http_hits);
        let http_thread = thread::spawn(move || -> Result<()> {
            for stream in http.incoming() {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let mut sock = stream?;
                let mut reader = BufReader::new(sock.try_clone()?);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line)? == 0 {
                    continue;
                }
                assert!(req_line.starts_with("GET /media/local/Doorbell%20Alert.wav "));
                let mut saw_auth = false;
                loop {
                    let mut hdr = String::new();
                    if reader.read_line(&mut hdr)? == 0 || hdr == "\r\n" {
                        break;
                    }
                    if hdr
                        .to_ascii_lowercase()
                        .starts_with("authorization: bearer ha-secret")
                    {
                        saw_auth = true;
                    }
                }
                assert!(saw_auth, "expected HA Bearer token for matching HA origin");
                hits_flag.fetch_add(1, Ordering::AcqRel);
                let _ = write!(
                    sock,
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    wav_bytes.len()
                );
                let _ = sock.write_all(&wav_bytes);
                let _ = sock.flush();
            }
            Ok(())
        });

        let ha = crate::home_assistant::Settings {
            url: format!("http://127.0.0.1:{http_port}"),
            token: "ha-secret".into(),
            ..crate::home_assistant::Settings::default()
        };
        let state = Arc::new(RwLock::new(MpdState {
            session: MediaSession {
                state: "playing",
                title: Some("Background Song".into()),
                app: Some("Spotify".into()),
                ..MediaSession::idle()
            },
            output: Output {
                volume: Some(80),
                muted: Some(false),
            },
        }));
        let (tx, rx) = mpsc::channel();
        let player = LocalPlayer::new(ha, tx.clone());
        let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let server = MpdServer::start_on(bind, String::new(), state, player.clone(), tx)?;

        let result = (|| -> Result<()> {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port()))?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut reader = BufReader::new(stream.try_clone()?);
            let mut greeting = String::new();
            reader.read_line(&mut greeting)?;
            assert!(greeting.starts_with("OK MPD "));

            // Reject unsafe file:// URI.
            stream.write_all(b"add \"file:///etc/passwd\"\n")?;
            assert!(read_response(&mut reader)?.starts_with("ACK [2@0] {add}"));

            // Standard Home Assistant play_media sequence: clear -> add -> play.
            let media_url =
                format!("http://127.0.0.1:{http_port}/media/local/Doorbell%20Alert.wav");
            stream.write_all(format!("clear\nadd \"{media_url}\"\nplay\n").as_bytes())?;
            assert_eq!(read_response(&mut reader)?, "OK\n");
            assert_eq!(read_response(&mut reader)?, "OK\n");
            assert_eq!(read_response(&mut reader)?, "OK\n");

            // Wait briefly for the first HTTP fetch to start real playback.
            let fetch_deadline = std::time::Instant::now() + Duration::from_secs(3);
            while http_hits.load(Ordering::Acquire) < 1
                && std::time::Instant::now() < fetch_deadline
            {
                thread::sleep(Duration::from_millis(20));
            }
            assert!(http_hits.load(Ordering::Acquire) >= 1);

            // While local alert is active, status & currentsong report HexaAgent playback.
            stream.write_all(b"status\ncurrentsong\nplaylistinfo\n")?;
            let status = read_response(&mut reader)?;
            let current = read_response(&mut reader)?;
            let playlist = read_response(&mut reader)?;
            assert!(status.contains("state: play\n"), "status was: {status}");
            assert!(status.contains("playlistlength: 1\n"));
            assert!(
                current.contains("Title: Doorbell Alert\n"),
                "current was: {current}"
            );
            assert!(current.contains("Name: HexaAgent\n"));
            assert!(playlist.contains("Title: Doorbell Alert\n"));

            // Pause and resume local playback without leaking desktop media key events.
            stream.write_all(b"pause 1\nstatus\npause 0\nstatus\n")?;
            assert_eq!(read_response(&mut reader)?, "OK\n");
            let paused_status = read_response(&mut reader)?;
            assert!(
                paused_status.contains("state: pause\n"),
                "got: {paused_status}"
            );
            assert_eq!(read_response(&mut reader)?, "OK\n");
            let resumed_status = read_response(&mut reader)?;
            assert!(
                resumed_status.contains("state: play\n"),
                "got: {resumed_status}"
            );

            // Stop local playback and verify it falls back cleanly to the desktop session.
            stream.write_all(b"stop\nstatus\ncurrentsong\n")?;
            assert_eq!(read_response(&mut reader)?, "OK\n");
            let after_stop = read_response(&mut reader)?;
            let after_current = read_response(&mut reader)?;
            assert!(after_stop.contains("state: play\n"));
            assert!(after_current.contains("Title: Background Song\n"));

            // Second alert plays to natural completion via addid + playid.
            stream.write_all(format!("addid \"{media_url}\"\n").as_bytes())?;
            let addid_resp = read_response(&mut reader)?;
            let song_id: u32 = addid_resp
                .lines()
                .find_map(|l| l.strip_prefix("Id: "))
                .context("missing Id from addid")?
                .parse()?;
            writeln!(stream, "playid {song_id}")?;
            assert_eq!(read_response(&mut reader)?, "OK\n");

            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if !player.snapshot().active {
                    break;
                }
                anyhow::ensure!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for short silent WAV playback to finish"
                );
                thread::sleep(Duration::from_millis(50));
            }
            assert!(player.playlist_info().is_empty());
            assert_eq!(http_hits.load(Ordering::Acquire), 2);

            // Ensure no desktop MpdAction was sent while local player handled play/pause/stop.
            while let Ok(msg) = rx.try_recv() {
                assert!(
                    !matches!(msg, Message::MpdAction(_)),
                    "unexpected desktop media key action during local playback"
                );
            }

            stream.write_all(b"close\n")?;
            Ok(())
        })();

        drop(server);
        player.shutdown();
        http_stop.store(true, Ordering::Release);
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, http_port));
        let _ = http_thread.join();
        result
    }

    #[test]
    fn mpd_server_disconnects_after_repeated_auth_failures() -> Result<()> {
        let state = Arc::new(RwLock::new(MpdState::default()));
        let (tx, _rx) = mpsc::channel();
        let player = LocalPlayer::new(crate::home_assistant::Settings::default(), tx.clone());
        let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let server = MpdServer::start_on(bind, "correct-secret".into(), state, player.clone(), tx)?;

        let result = (|| -> Result<()> {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port()))?;
            stream.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut reader = BufReader::new(stream.try_clone()?);
            let mut greeting = String::new();
            reader.read_line(&mut greeting)?;
            assert!(greeting.starts_with("OK MPD "));

            for _ in 0..MAX_AUTH_FAILURES {
                stream.write_all(b"password wrong\n")?;
                assert!(read_response(&mut reader)?.starts_with("ACK [3@0] {password}"));
            }

            let mut after = String::new();
            let _ = stream.write_all(b"ping\n");
            let read_res = reader.read_line(&mut after);
            assert!(
                matches!(read_res, Ok(0) | Err(_)),
                "expected disconnect after {MAX_AUTH_FAILURES} auth failures, got {read_res:?} ({after:?})"
            );
            Ok(())
        })();

        drop(server);
        player.shutdown();
        result
    }

    #[test]
    fn mpd_peer_filter_allows_local_networks_and_rejects_public_ips() {
        assert!(is_local_peer(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(is_local_peer(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))));
        assert!(is_local_peer(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(is_local_peer(IpAddr::V4(Ipv4Addr::new(100, 100, 1, 1))));
        assert!(!is_local_peer(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(is_local_peer(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_local_peer("fd12:3456::1".parse().unwrap()));
        assert!(is_local_peer("fe80::1".parse().unwrap()));
        assert!(is_local_peer("::ffff:192.168.1.5".parse().unwrap()));
        assert!(!is_local_peer("2001:4860:4860::8888".parse().unwrap()));
        assert!(!is_local_peer("::ffff:8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn mpd_refuses_empty_password_on_non_loopback_and_binds_ipv6_loopback() -> Result<()> {
        let state = Arc::new(RwLock::new(MpdState::default()));
        let (tx, _rx) = mpsc::channel();
        let player = LocalPlayer::new(crate::home_assistant::Settings::default(), tx.clone());
        let non_loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
        assert!(
            MpdServer::start_on(
                non_loopback,
                String::new(),
                Arc::clone(&state),
                player.clone(),
                tx.clone()
            )
            .is_err()
        );

        let v6_bind = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0);
        if let Ok(server) =
            MpdServer::start_on(v6_bind, "v6secret".into(), state, player.clone(), tx)
        {
            let stream = TcpStream::connect((Ipv6Addr::LOCALHOST, server.port()))?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            let mut reader = BufReader::new(stream.try_clone()?);
            let mut greeting = String::new();
            reader.read_line(&mut greeting)?;
            assert!(greeting.starts_with("OK MPD "));
            drop(stream);
            drop(server);
        }
        player.shutdown();
        Ok(())
    }

    #[test]
    fn mpd_drop_disconnects_idle_authenticated_clients_immediately() -> Result<()> {
        let state = Arc::new(RwLock::new(MpdState::default()));
        let (tx, _rx) = mpsc::channel();
        let player = LocalPlayer::new(crate::home_assistant::Settings::default(), tx.clone());
        let server = MpdServer::start(
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            0,
            "secret".into(),
            state,
            player.clone(),
            tx,
        )?;
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, server.port()))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        assert!(line.starts_with("OK MPD "));

        stream.write_all(b"password secret\n")?;
        stream.flush()?;
        line.clear();
        reader.read_line(&mut line)?;
        assert_eq!(line, "OK\n");

        // Dropping the server must tear down connected client sockets instead of waiting for READ_TIMEOUT.
        drop(server);
        line.clear();
        let read_res = reader.read_line(&mut line);
        assert!(
            matches!(read_res, Ok(0) | Err(_)),
            "expected immediate disconnect after server drop, got {read_res:?} ({line:?})"
        );
        player.shutdown();
        Ok(())
    }
}
