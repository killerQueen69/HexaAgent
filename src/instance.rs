//! Single-instance lock and graceful in-place upgrade handoff IPC.

use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(crate) const UPGRADE_STOP_ARG: &str = "--upgrade-stop";
const HANDOFF_WAIT: Duration = Duration::from_secs(6);
const POLL_STEP: Duration = Duration::from_millis(50);
const MAX_CONTROL_LINE_BYTES: usize = 64 * 1024;
const MAX_SHARE_PATHS: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopOutcome {
    Stopped,
    NotRunning,
}

#[derive(Debug)]
pub(crate) enum ControlEvent {
    Focus,
    Share(Vec<String>),
    UpgradeHandoff,
    #[cfg(target_os = "linux")]
    BinaryReplaced(PathBuf),
}

pub(crate) enum AcquireOutcome {
    Acquired {
        guard: InstanceGuard,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        upgraded: bool,
    },
    AlreadyRunning,
}

pub(crate) struct InstanceGuard {
    inner: platform::ServerGuard,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        self.inner.shutdown();
    }
}

/// Requests a running instance for `config_path` to shut down cleanly for an
/// in-place upgrade and waits until it releases its lock and exits.
pub(crate) fn request_upgrade_stop(config_path: &Path, timeout: Duration) -> Result<StopOutcome> {
    let dir = config_dir(config_path)?;
    platform::request_upgrade_stop(&dir, timeout)
}

/// Delivers shared file/folder paths to an already-running instance for `config_path`.
/// Returns `Ok(true)` if delivered, or `Ok(false)` if no running instance accepted them.
pub(crate) fn send_share(config_path: &Path, paths: &[String]) -> Result<bool> {
    if paths.is_empty() {
        return Ok(false);
    }
    let dir = config_dir(config_path)?;
    let cmd = format_share_command(paths)?;
    platform::try_send_share(&dir, &cmd)
}

/// Acquires single-instance ownership for `config_path`.
///
/// If an identical instance is already running, notifies it to focus (or share
/// `share_paths` when non-empty) and returns [`AcquireOutcome::AlreadyRunning`].
/// If an older or replaced binary is running, asks it to hand off cleanly and
/// waits to take over.
pub(crate) fn acquire<F>(
    config_path: &Path,
    share_paths: &[String],
    on_event: F,
) -> Result<AcquireOutcome>
where
    F: Fn(ControlEvent) + Send + Sync + 'static,
{
    let dir = config_dir(config_path)?;
    let fingerprint = current_fingerprint();
    let on_event: Arc<dyn Fn(ControlEvent) + Send + Sync> = Arc::new(on_event);
    acquire_with_fingerprint(&dir, &fingerprint, share_paths, on_event)
}

fn acquire_with_fingerprint(
    dir: &Path,
    fingerprint: &str,
    share_paths: &[String],
    on_event: Arc<dyn Fn(ControlEvent) + Send + Sync>,
) -> Result<AcquireOutcome> {
    let deadline = Instant::now() + HANDOFF_WAIT;
    let mut requested_handoff = false;
    let share_cmd = (!share_paths.is_empty())
        .then(|| format_share_command(share_paths))
        .transpose()?;

    loop {
        if let Some(guard) = platform::try_start_server(dir, fingerprint, Arc::clone(&on_event))? {
            return Ok(AcquireOutcome::Acquired {
                guard: InstanceGuard { inner: guard },
                upgraded: requested_handoff,
            });
        }

        if let Some(cmd) = share_cmd.as_deref() {
            if matches!(platform::try_send_share(dir, cmd), Ok(true)) {
                return Ok(AcquireOutcome::AlreadyRunning);
            }
        } else if !requested_handoff {
            match platform::send_launch(dir, fingerprint) {
                Ok(LaunchReply::Active) => return Ok(AcquireOutcome::AlreadyRunning),
                Ok(LaunchReply::Handoff(pid)) => {
                    requested_handoff = true;
                    if let Some(pid) = pid {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        platform::wait_pid_exit(pid, remaining);
                    }
                }
                Err(_) => {
                    // Existing instance may be starting up or shutting down; retry briefly.
                }
            }
        }

        if Instant::now() >= deadline {
            anyhow::bail!("Timed out waiting for the running HexaAgent instance to hand off");
        }
        std::thread::sleep(POLL_STEP);
    }
}

fn format_share_command(paths: &[String]) -> Result<String> {
    let mut slice: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .take(MAX_SHARE_PATHS)
        .collect();
    while !slice.is_empty() {
        let json = serde_json::to_string(&slice)?;
        let line = format!("SHARE {json}\n");
        if line.len() <= MAX_CONTROL_LINE_BYTES {
            return Ok(line);
        }
        let next_len = (slice.len() / 2).max(1);
        if next_len == slice.len() {
            anyhow::bail!("Shared path exceeds IPC control size limit");
        }
        slice.truncate(next_len);
    }
    anyhow::bail!("No valid paths to share")
}

#[derive(Debug, PartialEq, Eq)]
enum LaunchReply {
    Active,
    Handoff(Option<u32>),
}

fn config_dir(config_path: &Path) -> Result<PathBuf> {
    let parent = match config_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => std::env::current_dir().context("Determine current directory")?,
    };
    std::fs::create_dir_all(&parent)
        .with_context(|| format!("Create settings directory {}", parent.display()))?;
    Ok(std::fs::canonicalize(&parent).unwrap_or(parent))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn current_fingerprint() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let exe_tag = std::env::current_exe()
        .ok()
        .and_then(|path| exe_identity(&path))
        .unwrap_or_else(|| "unknown".into());
    format!("{version}|{exe_tag}")
}

fn exe_identity(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0u128, |d| d.as_nanos());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!("{}:{}:{modified}", meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let path_hash = fnv1a_64(canonical.to_string_lossy().to_lowercase().as_bytes());
        Some(format!("{path_hash:016x}:{}:{modified}", meta.len()))
    }
}

fn self_exe_replaced(initial_fingerprint: &str) -> bool {
    #[cfg(target_os = "linux")]
    if linux_replaced_exe().is_some() {
        return true;
    }
    current_fingerprint() != initial_fingerprint
}

#[cfg(target_os = "linux")]
fn linux_replaced_exe() -> Option<PathBuf> {
    let link = std::fs::read_link("/proc/self/exe").ok()?;
    let raw = link.to_string_lossy();
    let target = raw.strip_suffix(" (deleted)")?;
    let path = PathBuf::from(target);
    path.is_file().then_some(path)
}

fn parse_reply(line: &str) -> Option<LaunchReply> {
    let trimmed = line.trim();
    if trimmed == "ACTIVE" {
        return Some(LaunchReply::Active);
    }
    if let Some(rest) = trimmed.strip_prefix("HANDOFF") {
        let pid = rest.trim().parse::<u32>().ok();
        return Some(LaunchReply::Handoff(pid));
    }
    if let Some(rest) = trimmed.strip_prefix("OK") {
        let pid = rest.trim().parse::<u32>().ok();
        return Some(LaunchReply::Handoff(pid));
    }
    None
}

fn handle_command(
    line: &str,
    own_fingerprint: &str,
    on_event: &Arc<dyn Fn(ControlEvent) + Send + Sync>,
    handoff_sent: &AtomicBool,
) -> String {
    let trimmed = line.trim();
    let pid = std::process::id();
    if trimmed == "UPGRADE" {
        if !handoff_sent.swap(true, Ordering::AcqRel) {
            on_event(ControlEvent::UpgradeHandoff);
        }
        return format!("OK {pid}\n");
    }
    if let Some(payload) = trimmed.strip_prefix("SHARE ") {
        if let Ok(paths) = serde_json::from_str::<Vec<String>>(payload.trim()) {
            let paths: Vec<String> = paths
                .into_iter()
                .filter(|s| !s.is_empty())
                .take(MAX_SHARE_PATHS)
                .collect();
            if !paths.is_empty() {
                on_event(ControlEvent::Share(paths));
                return "ACTIVE\n".into();
            }
        }
        on_event(ControlEvent::Focus);
        return "ACTIVE\n".into();
    }
    if let Some(incoming) = trimmed.strip_prefix("LAUNCH ") {
        let incoming = incoming.trim();
        if incoming != own_fingerprint || self_exe_replaced(own_fingerprint) {
            if !handoff_sent.swap(true, Ordering::AcqRel) {
                on_event(ControlEvent::UpgradeHandoff);
            }
            return format!("HANDOFF {pid}\n");
        }
        on_event(ControlEvent::Focus);
        return "ACTIVE\n".into();
    }
    "ACTIVE\n".into()
}

#[cfg(unix)]
mod platform {
    use super::{
        ControlEvent, LaunchReply, MAX_CONTROL_LINE_BYTES, POLL_STEP, StopOutcome, fnv1a_64,
        handle_command, parse_reply,
    };
    use anyhow::{Context, Result};
    #[cfg(target_os = "linux")]
    use std::sync::{Condvar, Mutex};
    use std::{
        fs::{self, File, OpenOptions},
        io::{BufRead, BufReader, Read, Write},
        os::unix::{
            fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    const LOCK_FILE: &str = "instance.lock";
    const SOCK_FILE: &str = "instance.sock";
    const MAX_UNIX_SOCK_PATH: usize = 95;
    const IO_TIMEOUT: Duration = Duration::from_secs(2);

    pub(super) struct ServerGuard {
        stop: Arc<AtomicBool>,
        sock_path: PathBuf,
        listener_thread: Option<JoinHandle<()>>,
        #[cfg(target_os = "linux")]
        watcher_stop: Arc<(Mutex<bool>, Condvar)>,
        #[cfg(target_os = "linux")]
        watcher_thread: Option<JoinHandle<()>>,
        _lock_file: File,
    }

    impl ServerGuard {
        pub(super) fn shutdown(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(&self.sock_path);
            if let Some(handle) = self.listener_thread.take() {
                let _ = handle.join();
            }
            #[cfg(target_os = "linux")]
            {
                let (lock, cvar) = &*self.watcher_stop;
                if let Ok(mut stopped) = lock.lock() {
                    *stopped = true;
                    cvar.notify_all();
                }
                if let Some(handle) = self.watcher_thread.take() {
                    let _ = handle.join();
                }
            }
            let _ = fs::remove_file(&self.sock_path);
        }
    }

    fn lock_path(dir: &Path) -> PathBuf {
        dir.join(LOCK_FILE)
    }

    fn socket_path(dir: &Path) -> PathBuf {
        let in_dir = dir.join(SOCK_FILE);
        if in_dir.as_os_str().len() <= MAX_UNIX_SOCK_PATH {
            return in_dir;
        }
        let hash = fnv1a_64(dir.as_os_str().as_encoded_bytes());
        let fallback_dir = private_ipc_dir().unwrap_or_else(|_| std::env::temp_dir());
        let candidate = fallback_dir.join(format!("ha-{hash:016x}.sock"));
        if candidate.as_os_str().len() <= MAX_UNIX_SOCK_PATH {
            return candidate;
        }
        std::env::temp_dir().join(format!("hexa-agent-{hash:016x}.sock"))
    }

    fn private_ipc_dir() -> std::io::Result<PathBuf> {
        #[cfg(target_os = "linux")]
        let (base, name) = {
            use std::os::unix::fs::MetadataExt;
            let base = std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute() && p.is_dir())
                .unwrap_or_else(std::env::temp_dir);
            let name = match fs::metadata("/proc/self") {
                Ok(meta) => format!("ha-ipc-{}", meta.uid()),
                Err(_) => "ha-ipc".into(),
            };
            (base, name)
        };
        #[cfg(not(target_os = "linux"))]
        let (base, name) = (std::env::temp_dir(), "ha-ipc".to_owned());

        let dir = base.join(name);
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "IPC directory path is not a directory",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            if let Ok(self_meta) = fs::metadata("/proc/self")
                && meta.uid() != self_meta.uid()
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "IPC directory is owned by another user",
                ));
            }
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Refusing to use IPC directory with group or world permissions",
            ));
        }
        Ok(dir)
    }

    fn try_lock_dir(dir: &Path) -> Result<Option<File>> {
        let path = lock_path(dir);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("Open instance lock {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("Lock instance file {}", path.display()))
            }
        }
    }

    pub(super) fn try_start_server(
        dir: &Path,
        fingerprint: &str,
        on_event: Arc<dyn Fn(ControlEvent) + Send + Sync>,
    ) -> Result<Option<ServerGuard>> {
        let Some(lock_file) = try_lock_dir(dir)? else {
            return Ok(None);
        };
        let sock_path = socket_path(dir);
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)
            .with_context(|| format!("Bind control socket {}", sock_path.display()))?;
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));

        let stop = Arc::new(AtomicBool::new(false));
        let handoff_sent = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_handoff = Arc::clone(&handoff_sent);
        let thread_fp = fingerprint.to_owned();
        let thread_cb = Arc::clone(&on_event);
        let listener_thread = thread::Builder::new()
            .name("instance-control".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if thread_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = stream else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                    let mut line = String::new();
                    let mut reader = BufReader::new(&stream).take(MAX_CONTROL_LINE_BYTES as u64);
                    if reader.read_line(&mut line).is_ok() && !line.is_empty() {
                        let reply = handle_command(&line, &thread_fp, &thread_cb, &thread_handoff);
                        let _ = stream.write_all(reply.as_bytes());
                        let _ = stream.flush();
                    }
                }
            })
            .context("Spawn instance control thread")?;

        #[cfg(target_os = "linux")]
        let (watcher_stop, watcher_thread) = {
            let stop_pair = Arc::new((Mutex::new(false), Condvar::new()));
            let pair = Arc::clone(&stop_pair);
            let watcher_handoff = Arc::clone(&handoff_sent);
            let watcher_cb = Arc::clone(&on_event);
            let handle = thread::Builder::new()
                .name("upgrade-watch".into())
                .spawn(move || {
                    let (lock, cvar) = &*pair;
                    let Ok(mut stopped) = lock.lock() else {
                        return;
                    };
                    while !*stopped {
                        let (guard, _) = match cvar.wait_timeout(stopped, Duration::from_secs(5)) {
                            Ok(result) => result,
                            Err(_) => return,
                        };
                        stopped = guard;
                        if *stopped {
                            break;
                        }
                        if let Some(target_exe) = super::linux_replaced_exe() {
                            if !watcher_handoff.swap(true, Ordering::AcqRel) {
                                watcher_cb(ControlEvent::BinaryReplaced(target_exe));
                            }
                            break;
                        }
                    }
                })
                .ok();
            (stop_pair, handle)
        };

        Ok(Some(ServerGuard {
            stop,
            sock_path,
            listener_thread: Some(listener_thread),
            #[cfg(target_os = "linux")]
            watcher_stop,
            #[cfg(target_os = "linux")]
            watcher_thread,
            _lock_file: lock_file,
        }))
    }

    fn send_request(dir: &Path, request: &str) -> Result<LaunchReply> {
        let sock_path = socket_path(dir);
        let mut stream = UnixStream::connect(&sock_path)
            .with_context(|| format!("Connect to {}", sock_path.display()))?;
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        stream.write_all(request.as_bytes())?;
        stream.flush()?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line)?;
        parse_reply(&line).context("Unexpected response from running HexaAgent instance")
    }

    pub(super) fn send_launch(dir: &Path, fingerprint: &str) -> Result<LaunchReply> {
        send_request(dir, &format!("LAUNCH {fingerprint}\n"))
    }

    pub(super) fn try_send_share(dir: &Path, request: &str) -> Result<bool> {
        match send_request(dir, request) {
            Ok(_) => Ok(true),
            Err(_) => Ok(false),
        }
    }

    pub(super) fn request_upgrade_stop(dir: &Path, timeout: Duration) -> Result<StopOutcome> {
        if try_lock_dir(dir)?.is_some() {
            return Ok(StopOutcome::NotRunning);
        }
        let deadline = Instant::now() + timeout;
        let reply = loop {
            match send_request(dir, "UPGRADE\n") {
                Ok(reply) => break reply,
                Err(_) if try_lock_dir(dir)?.is_some() => return Ok(StopOutcome::Stopped),
                Err(_) if Instant::now() < deadline => thread::sleep(POLL_STEP),
                Err(error) => return Err(error),
            }
        };
        if let LaunchReply::Handoff(Some(pid)) = reply {
            let remaining = deadline.saturating_duration_since(Instant::now());
            wait_pid_exit(pid, remaining);
        }
        while Instant::now() < deadline {
            if try_lock_dir(dir)?.is_some() {
                return Ok(StopOutcome::Stopped);
            }
            thread::sleep(POLL_STEP);
        }
        anyhow::bail!("Timed out waiting for running HexaAgent instance to exit")
    }

    pub(super) fn wait_pid_exit(_pid: u32, _timeout: Duration) {
        // Lock release on Unix guarantees the previous instance has finished shutdown.
    }
}

#[cfg(windows)]
mod platform {
    use super::{
        ControlEvent, LaunchReply, POLL_STEP, StopOutcome, fnv1a_64, handle_command, parse_reply,
    };
    use anyhow::{Context, Result};
    use std::{
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };
    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
                ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree,
                WAIT_OBJECT_0,
            },
            Security::{
                Authorization::{
                    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                    SDDL_REVISION_1,
                },
                GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
                TOKEN_USER, TokenUser,
            },
            Storage::FileSystem::{
                CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE,
                FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile,
                WriteFile,
            },
            System::{
                IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
                Pipes::{
                    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
                    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
                },
                Threading::{
                    CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken,
                    PROCESS_SYNCHRONIZE, ResetEvent, SetEvent, WaitForMultipleObjects,
                    WaitForSingleObject,
                },
            },
        },
        core::{PCWSTR, PWSTR},
    };

    const CONTROL_IO_TIMEOUT_MS: u32 = 2_000;
    const CONTROL_DRAIN_TIMEOUT_MS: u32 = 250;

    struct OwnedHandle(HANDLE);

    // SAFETY: Win32 `HANDLE` values for named pipes and events are OS handles safe to transfer across threads.
    unsafe impl Send for OwnedHandle {}
    // SAFETY: `SetEvent` / `WaitForMultipleObjects` on Win32 event handles are thread-safe.
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is a valid owned handle not closed elsewhere.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    pub(super) struct ServerGuard {
        stop: Arc<AtomicBool>,
        stop_event: Arc<OwnedHandle>,
        listener_thread: Option<JoinHandle<()>>,
    }

    impl ServerGuard {
        pub(super) fn shutdown(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            // SAFETY: `stop_event` is a valid manual-reset Win32 event handle.
            let _ = unsafe { SetEvent(self.stop_event.0) };
            if let Some(handle) = self.listener_thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn current_user_sddl() -> Vec<u16> {
        let sddl = match current_user_sid_string() {
            Some(sid) => format!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{sid})"),
            None => String::from("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)"),
        };
        sddl.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn current_user_sid_string() -> Option<String> {
        let mut token = HANDLE::default();
        // SAFETY: Opens the current process token with read-only `TOKEN_QUERY` access.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
        let token = OwnedHandle(token);
        let mut needed = 0u32;
        // SAFETY: Queries required buffer size for `TokenUser`.
        let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
        let min_bytes = std::mem::size_of::<TOKEN_USER>() as u32;
        if needed < min_bytes || needed > 4096 {
            return None;
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        // SAFETY: `buf` is pointer-aligned, at least `needed` bytes, and lives through `GetTokenInformation`.
        unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .ok()?;
        // SAFETY: `GetTokenInformation(TokenUser)` initializes a pointer-aligned `TOKEN_USER` header in `buf`.
        let sid = unsafe { (*(buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };
        let mut sid_ptr = PWSTR::null();
        // SAFETY: Converts valid `sid` into a `LocalAlloc`-backed UTF-16 string freed below.
        unsafe { ConvertSidToStringSidW(sid, &mut sid_ptr) }.ok()?;
        if sid_ptr.0.is_null() {
            return None;
        }
        // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 string.
        let text = unsafe { sid_ptr.to_string().ok() };
        // SAFETY: `sid_ptr.0` was allocated by `ConvertSidToStringSidW`.
        let _ = unsafe { LocalFree(HLOCAL(sid_ptr.0.cast())) };
        text
    }

    /// Waits for an overlapped pipe operation with timeout and shutdown cancellation.
    /// Always cancels and drains in-flight I/O before returning.
    unsafe fn wait_overlapped(
        pipe: HANDLE,
        ov: &OVERLAPPED,
        io_event: HANDLE,
        stop_event: HANDLE,
        timeout_ms: u32,
    ) -> Option<u32> {
        let handles = [io_event, stop_event];
        // SAFETY: Caller guarantees all handles and `ov` are valid and live.
        let wait = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
        let mut transferred = 0u32;
        if wait == WAIT_OBJECT_0 {
            // SAFETY: `io_event` signaled completion for `ov`.
            return unsafe { GetOverlappedResult(pipe, ov, &mut transferred, false).ok() }
                .map(|()| transferred);
        }
        // SAFETY: Cancel and wait for kernel completion before caller drops `ov` or its buffer.
        unsafe {
            let _ = CancelIoEx(pipe, Some(std::ptr::from_ref(ov)));
            let _ = GetOverlappedResult(pipe, ov, &mut transferred, true);
        }
        None
    }

    fn pipe_name(dir: &Path) -> Vec<u16> {
        let normalized = dir.to_string_lossy().to_lowercase();
        let hash = fnv1a_64(normalized.as_bytes());
        format!(r"\\.\pipe\HexaAgentControl-{hash:016x}")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    fn open_pipe_client(name: &[u16]) -> std::result::Result<OwnedHandle, windows::core::Error> {
        // SAFETY: `name` is NUL-terminated UTF-16 for `CreateFileW`.
        unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .map(OwnedHandle)
        }
    }

    pub(super) fn try_start_server(
        dir: &Path,
        fingerprint: &str,
        on_event: Arc<dyn Fn(ControlEvent) + Send + Sync>,
    ) -> Result<Option<ServerGuard>> {
        let name = pipe_name(dir);
        let sddl = current_user_sddl();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is NUL-terminated UTF-16; `sd` is freed by `SdGuard`.
        let has_sd = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .is_ok()
        };
        struct SdGuard(PSECURITY_DESCRIPTOR);
        impl Drop for SdGuard {
            fn drop(&mut self) {
                if !self.0.0.is_null() {
                    // SAFETY: `self.0` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
                    let _ = unsafe { LocalFree(HLOCAL(self.0.0)) };
                }
            }
        }
        let _sd_guard = SdGuard(sd);
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let sa_ptr = has_sd.then_some(&sa as *const SECURITY_ATTRIBUTES);

        // SAFETY: Creates the exclusive first overlapped named-pipe instance scoped to the current user.
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                super::MAX_CONTROL_LINE_BYTES as u32,
                super::MAX_CONTROL_LINE_BYTES as u32,
                1000,
                sa_ptr,
            )
        };
        if pipe.is_invalid() {
            return Ok(None);
        }
        let pipe = OwnedHandle(pipe);

        // SAFETY: Creating manual-reset unnamed Win32 events for shutdown and overlapped pipe I/O.
        let stop_event = Arc::new(OwnedHandle(
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .context("Create control stop event")?,
        ));
        // SAFETY: Creating manual-reset unnamed Win32 event for overlapped pipe I/O.
        let io_event = OwnedHandle(
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .context("Create control I/O event")?,
        );

        let stop = Arc::new(AtomicBool::new(false));
        let handoff_sent = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_stop_event = Arc::clone(&stop_event);
        let thread_fp = fingerprint.to_owned();
        let listener_thread = thread::Builder::new()
            .name("instance-control".into())
            .spawn(move || {
                let pipe = pipe;
                let io_event = io_event;
                let mut chunk = [0u8; 4096];
                let mut raw = Vec::new();
                while !thread_stop.load(Ordering::SeqCst) {
                    // SAFETY: `io_event.0` is a valid manual-reset event.
                    let _ = unsafe { ResetEvent(io_event.0) };
                    let mut conn_ov = OVERLAPPED {
                        hEvent: io_event.0,
                        ..Default::default()
                    };
                    // SAFETY: `pipe.0` is a valid overlapped named pipe and `conn_ov` lives through `wait_overlapped`.
                    let connected = unsafe {
                        match ConnectNamedPipe(pipe.0, Some(std::ptr::from_mut(&mut conn_ov))) {
                            Ok(()) => true,
                            Err(err) if err.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
                            Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                                wait_overlapped(
                                    pipe.0,
                                    &conn_ov,
                                    io_event.0,
                                    thread_stop_event.0,
                                    INFINITE,
                                )
                                .is_some()
                            }
                            Err(_) => false,
                        }
                    };
                    if !connected {
                        if thread_stop.load(Ordering::SeqCst) {
                            break;
                        }
                        // SAFETY: Wait briefly or wake immediately on shutdown.
                        let _ = unsafe {
                            WaitForSingleObject(thread_stop_event.0, POLL_STEP.as_millis() as u32)
                        };
                        continue;
                    }
                    if thread_stop.load(Ordering::SeqCst) {
                        // SAFETY: `pipe.0` is connected and being shut down.
                        let _ = unsafe { DisconnectNamedPipe(pipe.0) };
                        break;
                    }

                    raw.clear();
                    while raw.len() < super::MAX_CONTROL_LINE_BYTES {
                        // SAFETY: `io_event.0` is a valid manual-reset event.
                        let _ = unsafe { ResetEvent(io_event.0) };
                        let mut read_ov = OVERLAPPED {
                            hEvent: io_event.0,
                            ..Default::default()
                        };
                        let remaining = super::MAX_CONTROL_LINE_BYTES - raw.len();
                        let slice_len = remaining.min(chunk.len());
                        // SAFETY: `chunk` and `read_ov` remain live through `wait_overlapped`.
                        let read_bytes = unsafe {
                            match ReadFile(
                                pipe.0,
                                Some(&mut chunk[..slice_len]),
                                None,
                                Some(std::ptr::from_mut(&mut read_ov)),
                            ) {
                                Ok(()) => {
                                    let mut transferred = 0u32;
                                    GetOverlappedResult(pipe.0, &read_ov, &mut transferred, false)
                                        .ok()
                                        .map(|()| transferred)
                                }
                                Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                                    wait_overlapped(
                                        pipe.0,
                                        &read_ov,
                                        io_event.0,
                                        thread_stop_event.0,
                                        CONTROL_IO_TIMEOUT_MS,
                                    )
                                }
                                Err(_) => None,
                            }
                        };
                        let Some(n) = read_bytes else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n as usize]);
                        if raw.contains(&b'\n') {
                            break;
                        }
                    }
                    if !raw.is_empty() {
                        let line = String::from_utf8_lossy(&raw);
                        let reply = handle_command(&line, &thread_fp, &on_event, &handoff_sent);
                        // SAFETY: `io_event.0` is a valid manual-reset event.
                        let _ = unsafe { ResetEvent(io_event.0) };
                        let mut write_ov = OVERLAPPED {
                            hEvent: io_event.0,
                            ..Default::default()
                        };
                        // SAFETY: `reply` and `write_ov` remain live through `wait_overlapped`.
                        let wrote = unsafe {
                            match WriteFile(
                                pipe.0,
                                Some(reply.as_bytes()),
                                None,
                                Some(std::ptr::from_mut(&mut write_ov)),
                            ) {
                                Ok(()) => true,
                                Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                                    wait_overlapped(
                                        pipe.0,
                                        &write_ov,
                                        io_event.0,
                                        thread_stop_event.0,
                                        CONTROL_IO_TIMEOUT_MS,
                                    )
                                    .is_some()
                                }
                                Err(_) => false,
                            }
                        };
                        if wrote && !thread_stop.load(Ordering::SeqCst) {
                            // Give the client up to 250 ms to read and close instead of blocking in `FlushFileBuffers`.
                            // SAFETY: `io_event.0` is a valid manual-reset event.
                            let _ = unsafe { ResetEvent(io_event.0) };
                            let mut drain = [0u8; 1];
                            let mut drain_ov = OVERLAPPED {
                                hEvent: io_event.0,
                                ..Default::default()
                            };
                            // SAFETY: `drain` and `drain_ov` remain live through `wait_overlapped`.
                            unsafe {
                                if let Err(err) = ReadFile(
                                    pipe.0,
                                    Some(&mut drain),
                                    None,
                                    Some(std::ptr::from_mut(&mut drain_ov)),
                                ) && err.code() == ERROR_IO_PENDING.to_hresult()
                                {
                                    let _ = wait_overlapped(
                                        pipe.0,
                                        &drain_ov,
                                        io_event.0,
                                        thread_stop_event.0,
                                        CONTROL_DRAIN_TIMEOUT_MS,
                                    );
                                }
                            }
                        }
                    }
                    // SAFETY: `pipe.0` is connected and ready to reset for the next client.
                    let _ = unsafe { DisconnectNamedPipe(pipe.0) };
                }
            })
            .context("Spawn instance control thread")?;

        Ok(Some(ServerGuard {
            stop,
            stop_event,
            listener_thread: Some(listener_thread),
        }))
    }

    fn send_request(dir: &Path, request: &str) -> Result<Option<LaunchReply>> {
        let name = pipe_name(dir);
        let deadline = Instant::now() + Duration::from_secs(2);
        let handle = loop {
            match open_pipe_client(&name) {
                Ok(handle) => break handle,
                Err(err) if err.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(None),
                Err(err)
                    if err.code() == ERROR_PIPE_BUSY.to_hresult() && Instant::now() < deadline =>
                {
                    // SAFETY: `name` is NUL-terminated UTF-16 for `WaitNamedPipeW`.
                    let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), 250) };
                }
                Err(err) => return Err(anyhow::anyhow!("Open control pipe: {err}")),
            }
        };

        let mut offset = 0usize;
        let bytes = request.as_bytes();
        while offset < bytes.len() {
            let mut written = 0u32;
            // SAFETY: `handle.0` is an open duplex pipe handle and `bytes[offset..]` is valid.
            unsafe { WriteFile(handle.0, Some(&bytes[offset..]), Some(&mut written), None) }
                .context("Write control pipe request")?;
            if written == 0 {
                anyhow::bail!("Control pipe closed while writing request");
            }
            offset += written as usize;
        }
        let mut buf = [0u8; 256];
        let mut read = 0u32;
        // SAFETY: `handle.0` is an open duplex pipe handle and `buf` is valid for writing.
        unsafe { ReadFile(handle.0, Some(&mut buf), Some(&mut read), None) }
            .context("Read control pipe response")?;
        let line = String::from_utf8_lossy(&buf[..read as usize]);
        let reply =
            parse_reply(&line).context("Unexpected response from running HexaAgent instance")?;
        Ok(Some(reply))
    }

    pub(super) fn send_launch(dir: &Path, fingerprint: &str) -> Result<LaunchReply> {
        send_request(dir, &format!("LAUNCH {fingerprint}\n"))?
            .context("Running HexaAgent control pipe closed before responding")
    }

    pub(super) fn try_send_share(dir: &Path, request: &str) -> Result<bool> {
        Ok(send_request(dir, request)?.is_some())
    }

    pub(super) fn request_upgrade_stop(dir: &Path, timeout: Duration) -> Result<StopOutcome> {
        let deadline = Instant::now() + timeout;
        let Some(reply) = send_request(dir, "UPGRADE\n")? else {
            return Ok(StopOutcome::NotRunning);
        };
        if let LaunchReply::Handoff(Some(pid)) = reply {
            let remaining = deadline.saturating_duration_since(Instant::now());
            wait_pid_exit(pid, remaining);
        }
        let name = pipe_name(dir);
        while Instant::now() < deadline {
            match open_pipe_client(&name) {
                Err(err) if err.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {
                    return Ok(StopOutcome::Stopped);
                }
                _ => thread::sleep(POLL_STEP),
            }
        }
        anyhow::bail!("Timed out waiting for running HexaAgent instance to exit")
    }

    pub(super) fn wait_pid_exit(pid: u32, timeout: Duration) {
        if pid == std::process::id() {
            return;
        }
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: Opening a process with `PROCESS_SYNCHRONIZE` and waiting on its exit handle.
        if let Ok(handle) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
            let handle = OwnedHandle(handle);
            // SAFETY: `handle.0` is a valid process handle with `PROCESS_SYNCHRONIZE`.
            let _ = unsafe { WaitForSingleObject(handle.0, millis) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, mpsc};

    fn temp_config(label: &str) -> (PathBuf, PathBuf) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("hexa-instance-{label}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");
        let cfg = dir.join("config.toml");
        (dir, cfg)
    }

    #[test]
    fn upgrade_stop_reports_not_running_when_idle() -> Result<()> {
        let (dir, cfg) = temp_config("idle");
        let result = request_upgrade_stop(&cfg, Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(result?, StopOutcome::NotRunning);
        Ok(())
    }

    #[test]
    fn same_fingerprint_focuses_existing_instance() -> Result<()> {
        let (dir, cfg) = temp_config("focus");
        let dir_canon = config_dir(&cfg)?;
        let (tx, rx) = mpsc::channel();
        let cb: Arc<dyn Fn(ControlEvent) + Send + Sync> = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let fingerprint = current_fingerprint();
        let first = acquire_with_fingerprint(&dir_canon, &fingerprint, &[], cb)?;
        let AcquireOutcome::Acquired {
            guard: _guard,
            upgraded,
        } = first
        else {
            panic!("first instance should acquire lock");
        };
        assert!(!upgraded);

        let second = acquire_with_fingerprint(&dir_canon, &fingerprint, &[], Arc::new(|_| {}))?;
        assert!(matches!(second, AcquireOutcome::AlreadyRunning));
        let event = rx.recv_timeout(Duration::from_secs(2))?;
        assert!(matches!(event, ControlEvent::Focus));

        drop(_guard);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn share_paths_deliver_to_running_instance() -> Result<()> {
        let (dir, cfg) = temp_config("share");
        let dir_canon = config_dir(&cfg)?;
        let (tx, rx) = mpsc::channel();
        let cb: Arc<dyn Fn(ControlEvent) + Send + Sync> = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let fingerprint = current_fingerprint();
        let first = acquire_with_fingerprint(&dir_canon, &fingerprint, &[], cb)?;
        let AcquireOutcome::Acquired { guard: _guard, .. } = first else {
            panic!("first instance should acquire lock");
        };

        let shared = vec!["/tmp/a file.txt".into(), "/tmp/my folder".into()];
        assert!(send_share(&cfg, &shared)?);
        let event = rx.recv_timeout(Duration::from_secs(2))?;
        match event {
            ControlEvent::Share(got) => assert_eq!(got, shared),
            other => panic!("expected Share event, got {other:?}"),
        }

        drop(_guard);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn different_fingerprint_triggers_graceful_handoff() -> Result<()> {
        let (dir, cfg) = temp_config("handoff");
        let dir_canon = config_dir(&cfg)?;
        let guard_slot: Arc<Mutex<Option<InstanceGuard>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel();
        let drop_slot = Arc::clone(&guard_slot);
        let cb: Arc<dyn Fn(ControlEvent) + Send + Sync> = Arc::new(move |event| {
            if matches!(event, ControlEvent::UpgradeHandoff) {
                let _ = tx.send(());
                let slot = Arc::clone(&drop_slot);
                std::thread::spawn(move || {
                    let _ = slot.lock().ok().and_then(|mut g| g.take());
                });
            }
        });
        let old_fingerprint = current_fingerprint();
        let new_fingerprint = format!("{old_fingerprint}-upgraded");
        let first = acquire_with_fingerprint(&dir_canon, &old_fingerprint, &[], cb)?;
        let AcquireOutcome::Acquired {
            guard,
            upgraded: first_upgraded,
        } = first
        else {
            panic!("first instance should acquire lock");
        };
        assert!(!first_upgraded);
        *guard_slot.lock().expect("lock guard slot") = Some(guard);

        let second = acquire_with_fingerprint(&dir_canon, &new_fingerprint, &[], Arc::new(|_| {}))?;
        let AcquireOutcome::Acquired {
            guard: _new_guard,
            upgraded: second_upgraded,
        } = second
        else {
            panic!("upgraded instance should take over after handoff");
        };
        assert!(second_upgraded);
        rx.recv_timeout(Duration::from_secs(2))?;

        drop(_new_guard);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn upgrade_stop_waits_for_running_instance_to_exit() -> Result<()> {
        let (dir, cfg) = temp_config("stop");
        let dir_canon = config_dir(&cfg)?;
        let guard_slot: Arc<Mutex<Option<InstanceGuard>>> = Arc::new(Mutex::new(None));
        let drop_slot = Arc::clone(&guard_slot);
        let cb: Arc<dyn Fn(ControlEvent) + Send + Sync> = Arc::new(move |event| {
            if matches!(event, ControlEvent::UpgradeHandoff) {
                let slot = Arc::clone(&drop_slot);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(80));
                    let _ = slot.lock().ok().and_then(|mut g| g.take());
                });
            }
        });
        let first = acquire_with_fingerprint(&dir_canon, "0.0.1|running", &[], cb)?;
        let AcquireOutcome::Acquired { guard, .. } = first else {
            panic!("first instance should acquire lock");
        };
        *guard_slot.lock().expect("lock guard slot") = Some(guard);

        let outcome = request_upgrade_stop(&cfg, Duration::from_secs(3))?;
        assert_eq!(outcome, StopOutcome::Stopped);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn upgrade_stop_retries_when_lock_held_before_socket_binds() -> Result<()> {
        let (dir, cfg) = temp_config("lock-window");
        let dir_canon = config_dir(&cfg)?;
        // Hold instance.lock briefly without binding instance.sock, then release to simulate startup/exit race.
        let lock_path = dir_canon.join("instance.lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        lock_file.try_lock()?;
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            drop(lock_file);
        });

        let outcome = request_upgrade_stop(&cfg, Duration::from_secs(2))?;
        releaser.join().expect("join releaser");
        assert_eq!(outcome, StopOutcome::Stopped);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
