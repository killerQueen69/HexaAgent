//! Sidecar process supervisor: piped NDJSON I/O, bounded stderr capture, graceful shutdown.
use super::protocol::{HostMessage, MAX_LINE_BYTES, PluginId, PluginMessage, read_bounded_line};
use crate::logging::log;
use anyhow::{Context, Result};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const MAX_STDERR_LINES: usize = 20;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub enum PluginEvent {
    Message(u64, PluginMessage),
    Exited {
        generation: u64,
        code: Option<i32>,
        last_stderr: Vec<String>,
    },
}

pub struct PluginProcess {
    id: PluginId,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    child: Arc<Mutex<Option<Child>>>,
}

impl PluginProcess {
    pub fn spawn<F>(
        id: PluginId,
        generation: u64,
        bin_path: &Path,
        work_dir: &Path,
        data_dir: &Path,
        log_path: PathBuf,
        on_event: F,
    ) -> Result<Self>
    where
        F: Fn(PluginId, PluginEvent) + Send + Sync + 'static,
    {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("Could not create plugin data dir {}", data_dir.display()))?;

        let mut cmd = Command::new(bin_path);
        cmd.current_dir(work_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("Could not spawn plugin {}", bin_path.display()))?;

        let stdin = child.stdin.take().context("Plugin stdin unavailable")?;
        let stdout = child.stdout.take().context("Plugin stdout unavailable")?;
        let stderr = child.stderr.take().context("Plugin stderr unavailable")?;

        let stdin_arc = Arc::new(Mutex::new(Some(stdin)));
        let child_arc = Arc::new(Mutex::new(Some(child)));
        let stderr_ring: Arc<Mutex<VecDeque<String>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));

        // Stderr reader thread (bounded ring buffer + agent log).
        let err_id = id.clone();
        let err_log = log_path.clone();
        let err_ring = Arc::clone(&stderr_ring);
        let _ = thread::Builder::new()
            .name(format!("plugin-{err_id}-err"))
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim_end_matches(['\r', '\n']);
                            if trimmed.is_empty() {
                                continue;
                            }
                            let clipped: String = trimmed.chars().take(512).collect();
                            log(&err_log, &format!("plugin[{err_id}] stderr: {clipped}"));
                            if let Ok(mut ring) = err_ring.lock() {
                                if ring.len() >= MAX_STDERR_LINES {
                                    ring.pop_front();
                                }
                                ring.push_back(clipped);
                            }
                        }
                    }
                }
            });

        // Stdout NDJSON reader thread; emits `Exited` on EOF.
        let out_id = id.clone();
        let out_log = log_path;
        let out_child = Arc::clone(&child_arc);
        let out_ring = Arc::clone(&stderr_ring);
        let on_event = Arc::new(on_event);
        thread::Builder::new()
            .name(format!("plugin-{out_id}-out"))
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
                        Ok(None) => break,
                        Ok(Some(line)) => {
                            if line.trim().is_empty() {
                                continue;
                            }
                            match serde_json::from_str::<PluginMessage>(&line) {
                                Ok(msg) => {
                                    on_event(out_id.clone(), PluginEvent::Message(generation, msg))
                                }
                                Err(err) => {
                                    log(
                                        &out_log,
                                        &format!("plugin[{out_id}] invalid NDJSON: {err}"),
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            log(
                                &out_log,
                                &format!("plugin[{out_id}] stdout read error: {err}"),
                            );
                        }
                    }
                }
                // Wait briefly for child exit status if not already reaped by `stop()`.
                let code = out_child
                    .lock()
                    .ok()
                    .and_then(|mut guard| {
                        let child = guard.as_mut()?;
                        for _ in 0..20 {
                            match child.try_wait() {
                                Ok(Some(status)) => return Some(status.code()),
                                Ok(None) => thread::sleep(Duration::from_millis(25)),
                                Err(_) => return None,
                            }
                        }
                        None
                    })
                    .flatten();
                let last_stderr = out_ring
                    .lock()
                    .map(|r| r.iter().cloned().collect())
                    .unwrap_or_default();
                on_event(
                    out_id,
                    PluginEvent::Exited {
                        generation,
                        code,
                        last_stderr,
                    },
                );
            })
            .context("Could not spawn plugin stdout reader")?;

        let proc = Self {
            id,
            stdin: stdin_arc,
            child: child_arc,
        };
        proc.send(&HostMessage::Init {
            data_dir: data_dir.to_string_lossy().into_owned(),
            host_version: env!("CARGO_PKG_VERSION").into(),
        })?;
        Ok(proc)
    }

    #[cfg(has_ui_probe)]
    pub fn pid(&self) -> Option<u32> {
        self.child
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(Child::id))
    }

    pub fn send(&self, msg: &HostMessage) -> Result<()> {
        let mut encoded = serde_json::to_string(msg)?;
        encoded.push('\n');
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| anyhow::anyhow!("plugin {} stdin lock poisoned", self.id))?;
        let stdin = guard
            .as_mut()
            .with_context(|| format!("plugin {} stdin closed", self.id))?;
        stdin.write_all(encoded.as_bytes())?;
        stdin.flush()?;
        Ok(())
    }

    pub fn stop(&mut self) {
        let _ = self.send(&HostMessage::Shutdown);
        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }
        let mut child = match self.child.lock() {
            Ok(mut guard) => guard.take(),
            Err(_) => None,
        };
        if let Some(ref mut child) = child {
            let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    _ => break,
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for PluginProcess {
    fn drop(&mut self) {
        self.stop();
    }
}
