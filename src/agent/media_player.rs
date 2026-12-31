//! Local audio playback engine for the Home Assistant `media_player` (MPD) entity.
//!
//! Fetches audio URLs (Home Assistant TTS, local media alerts, remote audio files/streams)
//! and plays them directly through the computer's speaker using native OS playback backends.

use super::{
    Message, create_private_temp_file, playback::MediaSession, resolve_ha_resource_url,
    same_ha_origin,
};
use crate::home_assistant::Settings as HaSettings;
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_URI_BYTES: usize = 4096;
const MAX_QUEUE_ITEMS: usize = 128;
const MAX_AUDIO_BYTES: usize = 512 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const TEMP_DIR_NAME: &str = "hexa-agent-media";
const TEMP_FILE_TTL: Duration = Duration::from_secs(3600);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
struct QueueItem {
    id: u32,
    uri: String,
    title: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlayState {
    Stopped,
    Playing,
    Paused,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LocalSnapshot {
    pub state: &'static str,
    pub active: bool,
    pub playlist_len: usize,
    pub song_pos: Option<usize>,
    pub song_id: Option<u32>,
    pub uri: Option<String>,
    pub title: Option<String>,
    pub elapsed: Option<u64>,
    pub duration: Option<u64>,
    pub repeat: bool,
    pub random: bool,
    pub single: bool,
    pub consume: bool,
}

struct PlayerInner {
    queue: Vec<QueueItem>,
    next_id: u32,
    state: PlayState,
    current_index: Option<usize>,
    generation: u64,
    cancel: Arc<AtomicBool>,
    elapsed_before_resume: Duration,
    resumed_at: Option<Instant>,
    duration: Option<u64>,
    repeat: bool,
    random: bool,
    single: bool,
    consume: bool,
    shutdown: bool,
    worker_running: bool,
    worker: Option<JoinHandle<()>>,
}

impl PlayerInner {
    fn new() -> Self {
        Self {
            queue: Vec::new(),
            next_id: 1,
            state: PlayState::Stopped,
            current_index: None,
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            elapsed_before_resume: Duration::ZERO,
            resumed_at: None,
            duration: None,
            repeat: false,
            random: false,
            single: false,
            consume: false,
            shutdown: false,
            worker_running: false,
            worker: None,
        }
    }

    fn bump_generation(&mut self) -> Arc<AtomicBool> {
        self.cancel.store(true, Ordering::Release);
        self.generation = self.generation.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        cancel
    }

    fn elapsed_secs(&self) -> u64 {
        let active = match (self.state, self.resumed_at) {
            (PlayState::Playing, Some(at)) => at.elapsed(),
            _ => Duration::ZERO,
        };
        (self.elapsed_before_resume + active).as_secs()
    }

    fn reset_timing(&mut self) {
        self.elapsed_before_resume = Duration::ZERO;
        self.resumed_at = Some(Instant::now());
        self.duration = None;
    }

    fn set_stopped(&mut self, clear_queue: bool) {
        self.state = PlayState::Stopped;
        self.current_index = None;
        self.elapsed_before_resume = Duration::ZERO;
        self.resumed_at = None;
        self.duration = None;
        if clear_queue {
            self.queue.clear();
        }
    }

    fn start_index(&mut self, index: usize) {
        self.bump_generation();
        self.current_index = Some(index);
        self.state = PlayState::Playing;
        self.reset_timing();
    }
}

struct Shared {
    inner: Mutex<PlayerInner>,
    cvar: Condvar,
    ha: RwLock<HaSettings>,
    tx: mpsc::Sender<Message>,
}

impl Shared {
    fn notify_state(&self) {
        let _ = self.tx.send(Message::LocalMediaChanged);
    }

    fn notify_error(&self, message: String) {
        let _ = self.tx.send(Message::LocalMediaError(message));
    }
}

#[derive(Clone)]
pub(super) struct LocalPlayer {
    shared: Arc<Shared>,
}

impl LocalPlayer {
    pub(super) fn new(ha: HaSettings, tx: mpsc::Sender<Message>) -> Self {
        Self {
            shared: Arc::new(Shared {
                inner: Mutex::new(PlayerInner::new()),
                cvar: Condvar::new(),
                ha: RwLock::new(ha),
                tx,
            }),
        }
    }

    pub(super) fn set_ha(&self, ha: &HaSettings) {
        let mut guard = self.shared.ha.write().unwrap_or_else(|e| e.into_inner());
        if *guard != *ha {
            *guard = ha.clone();
        }
    }

    fn ensure_worker(&self, inner: &mut PlayerInner) {
        if inner.worker.is_some() || inner.shutdown {
            return;
        }
        let shared = Arc::clone(&self.shared);
        inner.worker_running = true;
        if let Ok(handle) = thread::Builder::new()
            .name("media-player".into())
            .spawn(move || worker_loop(shared))
        {
            inner.worker = Some(handle);
        } else {
            inner.worker_running = false;
        }
    }

    pub(super) fn clear(&self) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let changed = inner.state != PlayState::Stopped || !inner.queue.is_empty();
        inner.bump_generation();
        inner.set_stopped(true);
        self.shared.cvar.notify_all();
        drop(inner);
        if changed {
            self.shared.notify_state();
        }
    }

    pub(super) fn add(&self, uri: &str) -> Result<u32> {
        self.add_at(uri, None)
    }

    pub(super) fn add_at(&self, uri: &str, pos: Option<usize>) -> Result<u32> {
        let clean = validate_media_uri(
            uri,
            &self.shared.ha.read().unwrap_or_else(|e| e.into_inner()),
        )?;
        let title = derive_title(&clean);
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(
            inner.queue.len() < MAX_QUEUE_ITEMS,
            "playlist queue is full"
        );
        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1).max(1);
        let item = QueueItem {
            id,
            uri: clean,
            title,
        };
        let insert_at = pos.map_or(inner.queue.len(), |p| p.min(inner.queue.len()));
        inner.queue.insert(insert_at, item);
        if let Some(cur) = inner.current_index
            && insert_at <= cur
        {
            inner.current_index = Some(cur + 1);
        }
        Ok(id)
    }

    fn remove_at(&self, mut inner: std::sync::MutexGuard<'_, PlayerInner>, pos: usize) {
        inner.queue.remove(pos);
        let changed = adjust_after_delete(&mut inner, pos);
        self.shared.cvar.notify_all();
        drop(inner);
        if changed {
            self.shared.notify_state();
        }
    }

    pub(super) fn delete(&self, pos: usize) -> Result<()> {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(pos < inner.queue.len(), "Bad song index");
        self.remove_at(inner, pos);
        Ok(())
    }

    pub(super) fn delete_id(&self, id: u32) -> Result<()> {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pos) = inner.queue.iter().position(|item| item.id == id) else {
            bail!("No such song");
        };
        self.remove_at(inner, pos);
        Ok(())
    }

    /// Returns `Ok(true)` if local playback handled the command, or `Ok(false)` if
    /// no local media is queued/active and the caller should fall back to desktop media keys.
    pub(super) fn play(&self, pos: Option<usize>) -> Result<bool> {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(idx) = pos {
            ensure!(idx < inner.queue.len(), "Bad song index");
            self.ensure_worker(&mut inner);
            inner.start_index(idx);
            self.shared.cvar.notify_all();
            drop(inner);
            self.shared.notify_state();
            return Ok(true);
        }
        match inner.state {
            PlayState::Paused => {
                inner.state = PlayState::Playing;
                inner.resumed_at = Some(Instant::now());
                self.shared.cvar.notify_all();
                drop(inner);
                self.shared.notify_state();
                Ok(true)
            }
            PlayState::Playing => Ok(true),
            PlayState::Stopped => {
                if inner.queue.is_empty() {
                    return Ok(false);
                }
                self.ensure_worker(&mut inner);
                inner.start_index(0);
                self.shared.cvar.notify_all();
                drop(inner);
                self.shared.notify_state();
                Ok(true)
            }
        }
    }

    pub(super) fn play_id(&self, id: Option<u32>) -> Result<bool> {
        let Some(id) = id else {
            return self.play(None);
        };
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(idx) = inner.queue.iter().position(|item| item.id == id) else {
            bail!("No such song");
        };
        self.ensure_worker(&mut inner);
        inner.start_index(idx);
        self.shared.cvar.notify_all();
        drop(inner);
        self.shared.notify_state();
        Ok(true)
    }

    /// `Some(true)` = pause, `Some(false)` = resume, `None` = toggle.
    pub(super) fn pause(&self, mode: Option<bool>) -> bool {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let target_pause = match (inner.state, mode) {
            (PlayState::Stopped, _) => return false,
            (PlayState::Playing, Some(false)) => return true,
            (PlayState::Paused, Some(true)) => return true,
            (PlayState::Playing, Some(true) | None) => true,
            (PlayState::Paused, Some(false) | None) => false,
        };
        if target_pause {
            if let Some(at) = inner.resumed_at.take() {
                inner.elapsed_before_resume += at.elapsed();
            }
            inner.state = PlayState::Paused;
        } else {
            inner.state = PlayState::Playing;
            inner.resumed_at = Some(Instant::now());
        }
        self.shared.cvar.notify_all();
        drop(inner);
        self.shared.notify_state();
        true
    }

    pub(super) fn stop(&self) -> bool {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state == PlayState::Stopped {
            return false;
        }
        inner.bump_generation();
        inner.set_stopped(true);
        self.shared.cvar.notify_all();
        drop(inner);
        self.shared.notify_state();
        true
    }

    pub(super) fn next(&self) -> bool {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state == PlayState::Stopped {
            return false;
        }
        let next_idx = match inner.current_index {
            Some(cur) if cur + 1 < inner.queue.len() => Some(cur + 1),
            _ if inner.repeat && !inner.queue.is_empty() => Some(0),
            _ => None,
        };
        if let Some(idx) = next_idx {
            inner.start_index(idx);
        } else {
            inner.bump_generation();
            inner.set_stopped(true);
        }
        self.shared.cvar.notify_all();
        drop(inner);
        self.shared.notify_state();
        true
    }

    pub(super) fn previous(&self) -> bool {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state == PlayState::Stopped {
            return false;
        }
        if inner.queue.is_empty() {
            inner.bump_generation();
            inner.set_stopped(true);
        } else {
            let prev_idx = inner.current_index.unwrap_or(0).saturating_sub(1);
            inner.start_index(prev_idx);
        }
        self.shared.cvar.notify_all();
        drop(inner);
        self.shared.notify_state();
        true
    }

    pub(super) fn set_repeat(&self, on: bool) {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .repeat = on;
    }

    pub(super) fn set_random(&self, on: bool) {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .random = on;
    }

    pub(super) fn set_single(&self, on: bool) {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .single = on;
    }

    pub(super) fn set_consume(&self, on: bool) {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .consume = on;
    }

    pub(super) fn playlist_info(&self) -> Vec<(usize, u32, String, String)> {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .queue
            .iter()
            .enumerate()
            .map(|(pos, item)| (pos, item.id, item.uri.clone(), item.title.clone()))
            .collect()
    }

    pub(super) fn snapshot(&self) -> LocalSnapshot {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let active = inner.state != PlayState::Stopped;
        let current = active
            .then_some(inner.current_index)
            .flatten()
            .and_then(|idx| inner.queue.get(idx).map(|item| (idx, item)));
        LocalSnapshot {
            state: match inner.state {
                PlayState::Playing => "playing",
                PlayState::Paused => "paused",
                PlayState::Stopped => "idle",
            },
            active,
            playlist_len: inner.queue.len(),
            song_pos: current.map(|(idx, _)| idx),
            song_id: current.map(|(_, item)| item.id),
            uri: current.map(|(_, item)| item.uri.clone()),
            title: current.map(|(_, item)| item.title.clone()),
            elapsed: active.then(|| inner.elapsed_secs()),
            duration: active.then_some(inner.duration).flatten(),
            repeat: inner.repeat,
            random: inner.random,
            single: inner.single,
            consume: inner.consume,
        }
    }

    pub(super) fn session_override(&self) -> Option<MediaSession> {
        let snap = self.snapshot();
        snap.active.then(|| MediaSession {
            state: snap.state,
            title: snap.title,
            artist: None,
            album: None,
            app: Some("HexaAgent".into()),
            duration: snap.duration,
            position: snap.elapsed,
            artwork_url: None,
        })
    }

    pub(super) fn shutdown(&self) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.shutdown = true;
        inner.bump_generation();
        inner.set_stopped(true);
        self.shared.cvar.notify_all();
        let handle = inner.worker.take();
        let (inner, _) = self
            .shared
            .cvar
            .wait_timeout_while(inner, Duration::from_millis(500), |s| s.worker_running)
            .unwrap_or_else(|e| e.into_inner());
        let exited = !inner.worker_running;
        drop(inner);
        if exited && let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn adjust_after_delete(inner: &mut PlayerInner, pos: usize) -> bool {
    let Some(cur) = inner.current_index else {
        return false;
    };
    if pos < cur {
        inner.current_index = Some(cur - 1);
        false
    } else if pos == cur {
        if inner.state != PlayState::Stopped {
            if cur < inner.queue.len() {
                inner.start_index(cur);
            } else {
                inner.bump_generation();
                inner.set_stopped(false);
            }
            true
        } else {
            inner.current_index = None;
            false
        }
    } else {
        false
    }
}

fn worker_loop(shared: Arc<Shared>) {
    struct WorkerRunningGuard(Arc<Shared>);
    impl Drop for WorkerRunningGuard {
        fn drop(&mut self) {
            let mut inner = self.0.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.worker_running = false;
            self.0.cvar.notify_all();
        }
    }
    let _running_guard = WorkerRunningGuard(Arc::clone(&shared));

    #[cfg(windows)]
    let _winrt = match WinRtGuard::init() {
        Ok(guard) => guard,
        Err(error) => {
            shared.notify_error(format!("Windows audio playback init failed: {error:#}"));
            return;
        }
    };

    loop {
        let (my_gen, uri, cancel) = {
            let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if inner.shutdown {
                    return;
                }
                if inner.state == PlayState::Playing
                    && let Some(idx) = inner.current_index
                    && let Some(item) = inner.queue.get(idx)
                {
                    break (
                        inner.generation,
                        item.uri.clone(),
                        Arc::clone(&inner.cancel),
                    );
                }
                inner = shared.cvar.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
        };

        let ha = shared.ha.read().unwrap_or_else(|e| e.into_inner()).clone();
        let source = match fetch_audio(&uri, &ha, &cancel) {
            Ok(FetchOutcome::Ready(source)) => source,
            Ok(FetchOutcome::Cancelled) => continue,
            Err(error) => {
                shared.notify_error(format!("Media playback fetch ({uri}): {error:#}"));
                finish_track(&shared, my_gen, true);
                continue;
            }
        };

        if cancel.load(Ordering::Acquire) {
            continue;
        }

        let detected_duration = source.duration_secs();
        let mut backend = match Backend::start(source, Arc::clone(&shared)) {
            Ok(backend) => backend,
            Err(error) => {
                shared.notify_error(format!("Media playback failed ({uri}): {error:#}"));
                finish_track(&shared, my_gen, true);
                continue;
            }
        };

        // Update duration and timing once actual audio output begins.
        {
            let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.generation != my_gen || inner.shutdown {
                backend.stop();
                continue;
            }
            inner.duration = detected_duration.or_else(|| backend.duration_secs());
            inner.elapsed_before_resume = Duration::ZERO;
            inner.resumed_at = (inner.state == PlayState::Playing).then(Instant::now);
        }
        shared.notify_state();

        let mut backend_paused = false;
        let mut failed = false;
        loop {
            let (gen_changed, desired_paused, shutdown) = {
                let inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                (
                    inner.generation != my_gen || inner.state == PlayState::Stopped,
                    inner.state == PlayState::Paused,
                    inner.shutdown,
                )
            };
            if gen_changed || shutdown {
                backend.stop();
                break;
            }
            if desired_paused != backend_paused {
                if let Err(error) = backend.set_paused(desired_paused) {
                    shared.notify_error(format!("Media pause/resume failed: {error:#}"));
                } else {
                    backend_paused = desired_paused;
                }
            }
            if let Some(dur) = backend.duration_secs() {
                let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.generation == my_gen && inner.duration.is_none() {
                    inner.duration = Some(dur);
                }
            }
            match backend.poll_finished() {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) => {
                    shared.notify_error(format!("Media playback error ({uri}): {error:#}"));
                    failed = true;
                    break;
                }
            }
            let inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.generation != my_gen || inner.state == PlayState::Stopped || inner.shutdown {
                drop(inner);
                backend.stop();
                break;
            }
            if (inner.state == PlayState::Paused) != backend_paused {
                continue;
            }
            let _ = shared
                .cvar
                .wait_timeout(inner, POLL_INTERVAL)
                .unwrap_or_else(|e| e.into_inner());
        }

        backend.stop();
        finish_track(&shared, my_gen, failed);
    }
}

fn finish_track(shared: &Shared, my_gen: u64, failed: bool) {
    let mut inner = shared.inner.lock().unwrap_or_else(|e| e.into_inner());
    if inner.generation != my_gen || inner.shutdown {
        return;
    }
    let Some(cur) = inner.current_index else {
        inner.set_stopped(true);
        drop(inner);
        shared.notify_state();
        return;
    };

    if inner.consume && cur < inner.queue.len() {
        inner.queue.remove(cur);
        if cur < inner.queue.len() && (!inner.single || !failed) {
            inner.start_index(cur);
        } else if inner.repeat && !failed && !inner.queue.is_empty() {
            inner.start_index(0);
        } else {
            inner.set_stopped(true);
        }
        drop(inner);
        shared.notify_state();
        return;
    }

    if inner.single {
        if inner.repeat && !failed && cur < inner.queue.len() {
            inner.start_index(cur);
        } else {
            inner.set_stopped(true);
        }
        drop(inner);
        shared.notify_state();
        return;
    }

    if cur + 1 < inner.queue.len() {
        inner.start_index(cur + 1);
    } else if inner.repeat && !failed && !inner.queue.is_empty() {
        inner.start_index(0);
    } else {
        inner.set_stopped(true);
    }
    drop(inner);
    shared.notify_state();
}

pub(crate) fn validate_media_uri(raw: &str, ha: &HaSettings) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "empty media URI");
    ensure!(trimmed.len() <= MAX_URI_BYTES, "media URI too long");
    ensure!(
        !trimmed.chars().any(|c| c.is_control()),
        "media URI contains control characters"
    );
    let (resolved, _) = resolve_media_url(trimmed, ha)?;
    Ok(resolved.into())
}

fn resolve_media_url(raw: &str, ha: &HaSettings) -> Result<(url::Url, bool)> {
    resolve_ha_resource_url(raw, ha, "media")
}

fn derive_title(raw_uri: &str) -> String {
    let Ok(parsed) = url::Url::parse(raw_uri) else {
        return "Audio".into();
    };
    let path = parsed.path();
    if path.contains("/api/tts_proxy/") {
        return "Home Assistant TTS".into();
    }
    if let Some(segment) = path.rsplit('/').find(|s| !s.is_empty()) {
        let decoded = percent_decode(segment);
        let stem = match decoded.rsplit_once('.') {
            Some((base, ext))
                if !base.is_empty()
                    && KNOWN_AUDIO_EXTS.contains(&ext.to_ascii_lowercase().as_str()) =>
            {
                base
            }
            _ => decoded.as_str(),
        };
        let cleaned = stem.trim();
        if !cleaned.is_empty() {
            return cleaned.to_owned();
        }
    }
    parsed.host_str().unwrap_or("Audio").to_owned()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

const KNOWN_AUDIO_EXTS: &[&str] = &[
    "mp3", "wav", "m4a", "aac", "flac", "ogg", "opus", "aiff", "aif", "caf", "wma", "webm",
];

enum FetchOutcome {
    Ready(AudioSource),
    Cancelled,
}

enum AudioSource {
    File {
        file: TempAudioFile,
        #[cfg_attr(any(windows, test), allow(dead_code))]
        ext: &'static str,
        duration: Option<u64>,
    },
    Stream {
        url: String,
    },
}

impl AudioSource {
    fn duration_secs(&self) -> Option<u64> {
        match self {
            Self::File { duration, .. } => *duration,
            Self::Stream { .. } => None,
        }
    }
}

struct TempAudioFile(PathBuf);

impl TempAudioFile {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempAudioFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn fetch_audio(raw_url: &str, ha: &HaSettings, cancel: &AtomicBool) -> Result<FetchOutcome> {
    let (mut current_url, _) = resolve_media_url(raw_url, ha)?;
    let agent = crate::home_assistant::media_http_client()?;

    let response = {
        let mut hops = 0usize;
        loop {
            if cancel.load(Ordering::Acquire) {
                return Ok(FetchOutcome::Cancelled);
            }
            let mut req = agent.get(current_url.as_str());
            if same_ha_origin(&current_url, ha) && !ha.token.is_empty() {
                req = req.set("Authorization", &format!("Bearer {}", ha.token));
            }
            let resp = match req.call() {
                Ok(resp) => resp,
                Err(ureq::Error::Status(code, _)) => bail!("HTTP status {code}"),
                Err(ureq::Error::Transport(err)) => bail!("HTTP request failed: {err}"),
            };
            if (300..400).contains(&resp.status()) {
                ensure!(hops < MAX_REDIRECTS, "Too many HTTP redirects");
                let loc = resp
                    .header("Location")
                    .context("Redirect missing Location header")?;
                let next = current_url
                    .join(loc)
                    .context("Invalid redirect Location URL")?;
                ensure!(
                    matches!(next.scheme(), "http" | "https"),
                    "Redirected media URL must use http or https"
                );
                ensure!(
                    next.username().is_empty() && next.password().is_none(),
                    "Redirected media URL must not embed credentials"
                );
                current_url = next;
                hops += 1;
                continue;
            }
            ensure!(
                (200..300).contains(&resp.status()),
                "HTTP status {}",
                resp.status()
            );
            break resp;
        }
    };

    let content_type = response
        .header("Content-Type")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if content_type.starts_with("text/html") || content_type == "application/json" {
        bail!("URL returned {content_type} instead of audio");
    }

    let is_live_stream = response.header("icy-metaint").is_some()
        || response.header("icy-name").is_some()
        || response.header("icy-br").is_some()
        || matches!(
            content_type.as_str(),
            "audio/mpegurl"
                | "audio/x-mpegurl"
                | "application/vnd.apple.mpegurl"
                | "application/x-mpegurl"
                | "audio/x-scpls"
        );
    if is_live_stream && !same_ha_origin(&current_url, ha) {
        return Ok(FetchOutcome::Ready(AudioSource::Stream {
            url: current_url.into(),
        }));
    }

    if let Some(len) = response
        .header("Content-Length")
        .and_then(|v| v.trim().parse::<usize>().ok())
        && len > MAX_AUDIO_BYTES
    {
        if !same_ha_origin(&current_url, ha) {
            return Ok(FetchOutcome::Ready(AudioSource::Stream {
                url: current_url.into(),
            }));
        }
        bail!(
            "Audio file exceeds {} MiB limit",
            MAX_AUDIO_BYTES / (1024 * 1024)
        );
    }

    let mut reader = response.into_reader();
    let mut first = vec![0u8; 32 * 1024];
    let mut head_len = 0usize;
    while head_len < first.len() {
        if cancel.load(Ordering::Acquire) {
            return Ok(FetchOutcome::Cancelled);
        }
        let n = reader
            .read(&mut first[head_len..])
            .context("Could not read audio response")?;
        if n == 0 {
            break;
        }
        head_len += n;
    }
    first.truncate(head_len);
    ensure!(!first.is_empty(), "Audio response was empty");

    let ext = detect_audio_extension(&first, &content_type, current_url.path());
    let (mut file, path) = create_private_temp_file(TEMP_DIR_NAME, "track", ext, TEMP_FILE_TTL)
        .context("Could not create temp audio file")?;
    let temp = TempAudioFile(path);

    file.write_all(&first)?;
    let mut total = first.len();
    let mut buf = [0u8; 32 * 1024];
    loop {
        if cancel.load(Ordering::Acquire) {
            drop(file);
            return Ok(FetchOutcome::Cancelled);
        }
        let n = reader
            .read(&mut buf)
            .context("Could not read audio stream")?;
        if n == 0 {
            break;
        }
        total += n;
        ensure!(
            total <= MAX_AUDIO_BYTES,
            "Audio download exceeds {} MiB limit",
            MAX_AUDIO_BYTES / (1024 * 1024)
        );
        file.write_all(&buf[..n])?;
    }
    file.flush()?;
    drop(file);

    let duration = match ext {
        "wav" => parse_wav_duration_secs(&first),
        "flac" => parse_flac_duration_secs(&first),
        _ => None,
    };
    Ok(FetchOutcome::Ready(AudioSource::File {
        file: temp,
        ext,
        duration,
    }))
}

fn detect_audio_extension(bytes: &[u8], content_type: &str, url_path: &str) -> &'static str {
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return "wav";
    }
    if bytes.starts_with(b"fLaC") {
        return "flac";
    }
    if bytes.starts_with(b"OggS") {
        return "ogg";
    }
    if bytes.starts_with(b"caff") {
        return "caf";
    }
    if bytes.len() >= 12
        && &bytes[..4] == b"FORM"
        && (&bytes[8..12] == b"AIFF" || &bytes[8..12] == b"AIFC")
    {
        return "aiff";
    }
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return "m4a";
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return "webm";
    }
    if bytes.starts_with(b"ID3") {
        return "mp3";
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] == 0xF1 || bytes[1] == 0xF9) {
        return "aac";
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0 {
        return "mp3";
    }

    match content_type {
        "audio/mpeg" | "audio/mp3" => return "mp3",
        "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => return "wav",
        "audio/ogg" | "application/ogg" => return "ogg",
        "audio/opus" => return "opus",
        "audio/flac" | "audio/x-flac" => return "flac",
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" => return "m4a",
        "audio/aac" | "audio/aacp" => return "aac",
        "audio/aiff" | "audio/x-aiff" => return "aiff",
        "audio/webm" => return "webm",
        _ => {}
    }

    if let Some((_, ext)) = url_path.rsplit_once('.') {
        let lower = ext.to_ascii_lowercase();
        for &known in KNOWN_AUDIO_EXTS {
            if lower == known {
                return known;
            }
        }
    }
    "mp3"
}

fn parse_wav_duration_secs(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < 44 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut offset = 12usize;
    let mut byte_rate = None;
    let mut data_size = None;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().ok()?) as usize;
        let payload_start = offset + 8;
        if id == b"fmt " && payload_start + 12 <= bytes.len() {
            let br = u32::from_le_bytes(
                bytes[payload_start + 8..payload_start + 12]
                    .try_into()
                    .ok()?,
            );
            if br > 0 {
                byte_rate = Some(u64::from(br));
            }
        } else if id == b"data" {
            data_size = Some(size as u64);
        }
        if byte_rate.is_some() && data_size.is_some() {
            break;
        }
        let padded = size + (size & 1);
        offset = payload_start.checked_add(padded)?;
    }
    let (br, ds) = (byte_rate?, data_size?);
    Some(ds.div_ceil(br))
}

fn parse_flac_duration_secs(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < 42 || &bytes[..4] != b"fLaC" {
        return None;
    }
    // RFC 9639 §8.1: first metadata block must be STREAMINFO (type 0, length 34).
    if (bytes[4] & 0x7F) != 0 {
        return None;
    }
    let block_len = ((bytes[5] as usize) << 16) | ((bytes[6] as usize) << 8) | (bytes[7] as usize);
    if block_len != 34 {
        return None;
    }
    // STREAMINFO bytes 10..18 (file offsets 18..26):
    // 20-bit sample rate | 3-bit channels-1 | 5-bit bps-1 | 36-bit total samples.
    let packed = u64::from_be_bytes(bytes[18..26].try_into().ok()?);
    let sample_rate = packed >> 44;
    let total_samples = packed & 0x000F_FFFF_FFFF;
    if sample_rate == 0 || total_samples == 0 {
        return None;
    }
    Some(total_samples.div_ceil(sample_rate))
}

#[cfg(all(not(test), any(target_os = "macos", target_os = "linux")))]
struct Backend {
    child: Option<std::process::Child>,
    _temp: Option<TempAudioFile>,
}

#[cfg(all(not(test), any(target_os = "macos", target_os = "linux")))]
impl Backend {
    fn start(source: AudioSource, _shared: Arc<Shared>) -> Result<Self> {
        let (child, temp) = match source {
            AudioSource::File { file, ext, .. } => {
                let child = spawn_unix_file_player(file.path(), ext)?;
                (child, Some(file))
            }
            AudioSource::Stream { url } => {
                let child = spawn_unix_stream_player(&url)?;
                (child, None)
            }
        };
        Ok(Self {
            child: Some(child),
            _temp: temp,
        })
    }

    fn set_paused(&mut self, paused: bool) -> Result<()> {
        let Some(child) = &self.child else {
            return Ok(());
        };
        #[cfg(target_os = "macos")]
        const SIGSTOP: i32 = 17;
        #[cfg(target_os = "macos")]
        const SIGCONT: i32 = 19;
        #[cfg(target_os = "linux")]
        const SIGSTOP: i32 = 19;
        #[cfg(target_os = "linux")]
        const SIGCONT: i32 = 18;

        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }

        let pid = i32::try_from(child.id()).context("Invalid player process ID")?;
        ensure!(pid > 0, "Invalid player process ID");
        let sig = if paused { SIGSTOP } else { SIGCONT };
        // SAFETY: `pid` is a strictly positive child PID owned by this process and `sig` is `SIGSTOP` or `SIGCONT`.
        let rc = unsafe { kill(pid, sig) };
        ensure!(rc == 0, "Could not signal audio player process");
        Ok(())
    }

    fn poll_finished(&mut self) -> Result<bool> {
        let Some(child) = &mut self.child else {
            return Ok(true);
        };
        match child.try_wait().context("Checking audio player status")? {
            None => Ok(false),
            Some(status) => {
                self.child = None;
                if status.success() {
                    Ok(true)
                } else {
                    bail!("Audio player exited with {status}")
                }
            }
        }
    }

    fn duration_secs(&self) -> Option<u64> {
        None
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self._temp = None;
    }
}

#[cfg(all(not(test), any(target_os = "macos", target_os = "linux")))]
impl Drop for Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

// Headless CI runners across platforms may lack audio hardware or stall OS players.
#[cfg(test)]
struct Backend {
    duration: Duration,
    elapsed: Duration,
    started_at: Option<Instant>,
    _temp: Option<TempAudioFile>,
}

#[cfg(test)]
impl Backend {
    fn start(source: AudioSource, _shared: Arc<Shared>) -> Result<Self> {
        let duration = Duration::from_millis(
            source
                .duration_secs()
                .map_or(600, |secs| secs.saturating_mul(1000).clamp(300, 1000)),
        );
        let temp = match source {
            AudioSource::File { file, .. } => {
                ensure!(
                    file.path().is_file(),
                    "Temp audio file missing: {}",
                    file.path().display()
                );
                Some(file)
            }
            AudioSource::Stream { url } => {
                ensure!(!url.is_empty(), "Empty stream URL");
                None
            }
        };
        Ok(Self {
            duration,
            elapsed: Duration::ZERO,
            started_at: Some(Instant::now()),
            _temp: temp,
        })
    }

    fn set_paused(&mut self, paused: bool) -> Result<()> {
        if paused {
            if let Some(started) = self.started_at.take() {
                self.elapsed += started.elapsed();
            }
        } else if self.started_at.is_none() {
            self.started_at = Some(Instant::now());
        }
        Ok(())
    }

    fn poll_finished(&mut self) -> Result<bool> {
        let total = self.elapsed + self.started_at.map_or(Duration::ZERO, |s| s.elapsed());
        if total >= self.duration {
            self.started_at = None;
            self._temp = None;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn duration_secs(&self) -> Option<u64> {
        None
    }

    fn stop(&mut self) {
        self.started_at = None;
        self._temp = None;
    }
}

#[cfg(all(not(test), any(target_os = "macos", target_os = "linux")))]
fn spawn_first_available(candidates: &[(&str, Vec<&str>)]) -> Result<Option<std::process::Child>> {
    use std::process::{Command, Stdio};

    for (bin, args) in candidates {
        match Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => return Ok(Some(child)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(None)
}

#[cfg(all(not(test), any(target_os = "macos", target_os = "linux")))]
fn ffplay_and_mpv(target: &str) -> [(&'static str, Vec<&str>); 2] {
    [
        (
            "ffplay",
            vec!["-nodisp", "-autoexit", "-loglevel", "error", "-i", target],
        ),
        (
            "mpv",
            vec![
                "--no-video",
                "--no-terminal",
                "--really-quiet",
                "--",
                target,
            ],
        ),
    ]
}

#[cfg(all(not(test), target_os = "macos"))]
fn spawn_unix_file_player(path: &Path, ext: &str) -> Result<std::process::Child> {
    use std::process::{Command, Stdio};

    let path_str = path.to_str().context("Non-UTF-8 temp audio path")?;
    // afplay handles WAV, MP3, M4A, AAC, FLAC, AIFF, CAF natively through CoreAudio.
    // For OGG/Opus/WebM, prefer ffplay/mpv if installed before falling back to afplay.
    if matches!(ext, "ogg" | "opus" | "webm")
        && let Some(child) = spawn_first_available(&ffplay_and_mpv(path_str))?
    {
        return Ok(child);
    }

    Command::new("/usr/bin/afplay")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Could not start /usr/bin/afplay")
}

#[cfg(all(not(test), target_os = "macos"))]
fn spawn_unix_stream_player(url: &str) -> Result<std::process::Child> {
    spawn_first_available(&ffplay_and_mpv(url))?
        .context("Live audio streams on macOS require ffplay or mpv")
}

#[cfg(all(target_os = "linux", not(test)))]
fn spawn_unix_file_player(path: &Path, ext: &str) -> Result<std::process::Child> {
    let path_str = path.to_str().context("Non-UTF-8 temp audio path")?;
    let mut candidates: Vec<(&str, Vec<&str>)> = Vec::new();
    if ext == "wav" {
        candidates.push(("pw-play", vec![path_str]));
        candidates.push(("paplay", vec![path_str]));
    }
    candidates.extend(ffplay_and_mpv(path_str));
    candidates.push((
        "gst-play-1.0",
        vec!["--no-interactive", "--quiet", path_str],
    ));
    if ext == "mp3" {
        candidates.push(("mpg123", vec!["-q", "--", path_str]));
    }
    if ext != "wav" {
        candidates.push(("pw-play", vec![path_str]));
        candidates.push(("paplay", vec![path_str]));
    } else {
        candidates.push(("aplay", vec!["-q", "--", path_str]));
    }

    spawn_first_available(&candidates)?.context(
        "No supported audio player found (tried pw-play, paplay, ffplay, mpv, gst-play-1.0)",
    )
}

#[cfg(all(target_os = "linux", not(test)))]
fn spawn_unix_stream_player(url: &str) -> Result<std::process::Child> {
    let mut candidates = Vec::from(ffplay_and_mpv(url));
    candidates.push(("gst-play-1.0", vec!["--no-interactive", "--quiet", url]));
    spawn_first_available(&candidates)?
        .context("Live audio streams on Linux require ffplay, mpv, or gst-play-1.0")
}

#[cfg(windows)]
struct WinRtGuard;

#[cfg(windows)]
impl WinRtGuard {
    fn init() -> Result<Self> {
        use ::windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
        // SAFETY: Initializes WinRT on this dedicated playback worker thread; paired with `RoUninitialize` in `Drop`.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}

#[cfg(windows)]
impl Drop for WinRtGuard {
    fn drop(&mut self) {
        use ::windows::Win32::System::WinRT::RoUninitialize;
        // SAFETY: Paired with the successful `RoInitialize` in `WinRtGuard::init` on the same thread.
        unsafe { RoUninitialize() };
    }
}

#[cfg(all(not(test), windows))]
struct Backend {
    player: Option<::windows::Media::Playback::MediaPlayer>,
    ended: Arc<AtomicBool>,
    failed: Arc<Mutex<Option<String>>>,
    _temp: Option<TempAudioFile>,
}

#[cfg(all(not(test), windows))]
impl Backend {
    fn start(source: AudioSource, shared: Arc<Shared>) -> Result<Self> {
        use ::windows::{
            Foundation::{TypedEventHandler, Uri},
            Media::{
                Core::MediaSource,
                Playback::{MediaPlayer, MediaPlayerFailedEventArgs},
            },
            core::{HSTRING, IInspectable},
        };

        let (uri_string, temp) = match source {
            AudioSource::File { file, .. } => {
                let url = url::Url::from_file_path(file.path()).map_err(|()| {
                    anyhow::anyhow!("Could not convert temp audio path to file URI")
                })?;
                (url.to_string(), Some(file))
            }
            AudioSource::Stream { url } => (url, None),
        };

        let player = MediaPlayer::new()?;
        // Prevent HexaAgent alerts from hijacking Windows GSMTC (Spotify/browser media controls).
        if let Ok(cm) = player.CommandManager() {
            let _ = cm.SetIsEnabled(false);
        }

        let ended = Arc::new(AtomicBool::new(false));
        let failed: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let ended_cb = Arc::clone(&ended);
        let shared_end = Arc::clone(&shared);
        player.MediaEnded(&TypedEventHandler::<MediaPlayer, IInspectable>::new(
            move |_, _| {
                ended_cb.store(true, Ordering::Release);
                shared_end.cvar.notify_all();
                Ok(())
            },
        ))?;

        let failed_cb = Arc::clone(&failed);
        let shared_fail = Arc::clone(&shared);
        player.MediaFailed(
            &TypedEventHandler::<MediaPlayer, MediaPlayerFailedEventArgs>::new(move |_, args| {
                let msg = args
                    .as_ref()
                    .and_then(|a| a.ErrorMessage().ok())
                    .map(|s| s.to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Windows media playback failed".into());
                *failed_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
                shared_fail.cvar.notify_all();
                Ok(())
            }),
        )?;

        let uri = Uri::CreateUri(&HSTRING::from(uri_string))?;
        let media_source = MediaSource::CreateFromUri(&uri)?;
        player.SetSource(&media_source)?;
        player.Play()?;

        Ok(Self {
            player: Some(player),
            ended,
            failed,
            _temp: temp,
        })
    }

    fn set_paused(&mut self, paused: bool) -> Result<()> {
        let Some(player) = &self.player else {
            return Ok(());
        };
        if paused {
            player.Pause()?;
        } else {
            player.Play()?;
        }
        Ok(())
    }

    fn poll_finished(&mut self) -> Result<bool> {
        if let Some(msg) = self.failed.lock().unwrap_or_else(|e| e.into_inner()).take() {
            bail!("{msg}");
        }
        Ok(self.ended.load(Ordering::Acquire))
    }

    fn duration_secs(&self) -> Option<u64> {
        let session = self.player.as_ref()?.PlaybackSession().ok()?;
        let dur = session.NaturalDuration().ok()?.Duration;
        (dur > 0).then_some((dur / 10_000_000) as u64)
    }

    fn stop(&mut self) {
        if let Some(player) = self.player.take() {
            let _ = player.Pause();
            let _ = player.Close();
        }
        self._temp = None;
    }
}

#[cfg(all(not(test), windows))]
impl Drop for Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(all(not(test), not(any(windows, target_os = "macos", target_os = "linux"))))]
struct Backend;

#[cfg(all(not(test), not(any(windows, target_os = "macos", target_os = "linux"))))]
impl Backend {
    fn start(_source: AudioSource, _shared: Arc<Shared>) -> Result<Self> {
        bail!("Local audio playback is only supported on Windows, macOS, and Linux")
    }
    fn set_paused(&mut self, _paused: bool) -> Result<()> {
        Ok(())
    }
    fn poll_finished(&mut self) -> Result<bool> {
        Ok(true)
    }
    fn duration_secs(&self) -> Option<u64> {
        None
    }
    fn stop(&mut self) {}
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn silent_wav(duration_ms: u32) -> Vec<u8> {
        let sample_rate: u32 = 8000;
        let channels: u16 = 1;
        let bits_per_sample: u16 = 16;
        let num_samples = (sample_rate * duration_ms) / 1000;
        let data_size = num_samples * u32::from(channels) * u32::from(bits_per_sample / 8);
        let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample / 8);
        let block_align = channels * (bits_per_sample / 8);
        let mut out = Vec::with_capacity(44 + data_size as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_size).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_size.to_le_bytes());
        out.resize(44 + data_size as usize, 0);
        out
    }

    #[test]
    fn validates_and_resolves_media_urls_safely() {
        let ha = HaSettings {
            url: "http://ha.local:8123".into(),
            token: "secret".into(),
            ..HaSettings::default()
        };
        let (rel, auth) = resolve_media_url("/api/tts_proxy/abc.mp3", &ha).unwrap();
        assert_eq!(rel.as_str(), "http://ha.local:8123/api/tts_proxy/abc.mp3");
        assert!(auth);

        let (ext, auth) = resolve_media_url("https://example.com/alert.wav", &ha).unwrap();
        assert_eq!(ext.as_str(), "https://example.com/alert.wav");
        assert!(!auth);

        assert!(validate_media_uri("file:///etc/passwd", &ha).is_err());
        assert!(validate_media_uri("http://user:pass@ha.local:8123/x.mp3", &ha).is_err());
        assert!(validate_media_uri("", &ha).is_err());
        assert!(validate_media_uri("http://ha.local:8123/a\nb.mp3", &ha).is_err());
        assert!(validate_media_uri("/local/a.mp3", &HaSettings::default()).is_err());
    }

    #[test]
    fn derives_titles_detects_formats_and_parses_wav_duration() {
        assert_eq!(
            derive_title("http://ha.local:8123/api/tts_proxy/9f8e7d_en_-_piper.mp3"),
            "Home Assistant TTS"
        );
        assert_eq!(
            derive_title("http://ha.local:8123/media/local/Doorbell%20Chime.mp3?authSig=xyz"),
            "Doorbell Chime"
        );
        assert_eq!(
            derive_title("https://radio.example.com/"),
            "radio.example.com"
        );

        let wav = silent_wav(1500);
        assert_eq!(
            detect_audio_extension(&wav, "application/octet-stream", "/x"),
            "wav"
        );
        assert_eq!(parse_wav_duration_secs(&wav), Some(2));
        assert_eq!(detect_audio_extension(b"ID3\x04\x00", "", "/x"), "mp3");
        assert_eq!(detect_audio_extension(b"fLaC\x00", "", "/x"), "flac");
        assert_eq!(detect_audio_extension(b"OggS\x00", "", "/x"), "ogg");
        assert_eq!(detect_audio_extension(b"0000", "audio/mpeg", "/x"), "mp3");
        assert_eq!(
            detect_audio_extension(b"0000", "", "/sounds/alarm.m4a"),
            "m4a"
        );
    }

    fn flac_streaminfo_header(
        sample_rate: u32,
        channels: u8,
        bps: u8,
        total_samples: u64,
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(42);
        out.extend_from_slice(b"fLaC");
        out.push(0x80); // last metadata block, type 0 = STREAMINFO
        out.extend_from_slice(&[0x00, 0x00, 34]); // length = 34
        out.extend_from_slice(&[0u8; 10]); // min/max block & frame sizes
        let packed = (u64::from(sample_rate & 0xF_FFFF) << 44)
            | (u64::from((channels.saturating_sub(1)) & 0x7) << 41)
            | (u64::from((bps.saturating_sub(1)) & 0x1F) << 36)
            | (total_samples & 0x000F_FFFF_FFFF);
        out.extend_from_slice(&packed.to_be_bytes());
        out.extend_from_slice(&[0u8; 16]); // MD5
        out
    }

    #[test]
    fn parses_flac_duration_from_streaminfo() {
        let cd = flac_streaminfo_header(44_100, 2, 16, 44_100 * 183 + 1);
        assert_eq!(parse_flac_duration_secs(&cd), Some(184));

        // Hi-res 24-bit / 96 kHz, > 2^32 samples (>12h) exercises upper 4 bits of 36-bit field.
        let hires = flac_streaminfo_header(96_000, 2, 24, 96_000 * 45_000);
        assert_eq!(parse_flac_duration_secs(&hires), Some(45_000));

        // Unknown sample count (0) or invalid/truncated headers return None.
        let unknown = flac_streaminfo_header(48_000, 2, 16, 0);
        assert_eq!(parse_flac_duration_secs(&unknown), None);
        assert_eq!(parse_flac_duration_secs(&cd[..41]), None);
        let mut bad_type = cd.clone();
        bad_type[4] = 0x84; // VORBIS_COMMENT instead of STREAMINFO
        assert_eq!(parse_flac_duration_secs(&bad_type), None);
    }

    #[test]
    fn oversized_external_audio_falls_back_to_stream() -> Result<()> {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req = [0u8; 1024];
                let _ = stream.read(&mut req);
                let oversized = MAX_AUDIO_BYTES + 1;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/flac\r\nContent-Length: {oversized}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let url = format!("http://{addr}/huge.flac");
        let cancel = AtomicBool::new(false);

        // External origin: streams directly instead of hitting download cap.
        let ext_ha = HaSettings::default();
        match fetch_audio(&url, &ext_ha, &cancel)? {
            FetchOutcome::Ready(AudioSource::Stream { url: got }) => assert_eq!(got, url),
            _ => panic!("expected external oversized file to stream"),
        }

        // Same HA origin: still enforces the download limit since HA auth may be required.
        let same_ha = HaSettings {
            url: format!("http://{addr}"),
            token: "secret".into(),
            ..HaSettings::default()
        };
        let err = match fetch_audio(&url, &same_ha, &cancel) {
            Err(e) => e,
            Ok(_) => panic!("expected same-origin oversized file to fail"),
        };
        assert!(err.to_string().contains("MiB limit"));

        let _ = server.join();
        Ok(())
    }

    #[test]
    fn queue_operations_and_fallback_work() -> Result<()> {
        let (tx, _rx) = mpsc::channel();
        let player = LocalPlayer::new(HaSettings::default(), tx);

        // Empty queue falls back to desktop media keys.
        assert!(!player.play(None)?);
        assert!(!player.pause(None));
        assert!(!player.stop());
        assert!(!player.next());
        assert!(!player.previous());

        let id1 = player.add("http://127.0.0.1:9/first.wav")?;
        let id2 = player.add("http://127.0.0.1:9/second.mp3")?;
        assert_ne!(id1, id2);
        let list = player.playlist_info();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].3, "first");
        assert_eq!(list[1].3, "second");

        player.delete_id(id1)?;
        assert_eq!(player.playlist_info().len(), 1);
        player.clear();
        assert!(player.playlist_info().is_empty());
        player.shutdown();
        Ok(())
    }
}
