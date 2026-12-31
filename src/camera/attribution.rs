//! Observe Control Center's camera attribution without opening a capture session.
use crate::agent::Message;
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSRunningApplication;
use objc2_foundation::NSString;
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const PREFIX: &str = "Frame publisher cameras changed to ";
const PREDICATE: &str = "subsystem == 'com.apple.controlcenter' AND category == 'captureFrameReceiver' AND eventMessage BEGINSWITH 'Frame publisher cameras changed to '";

pub(super) struct Monitor {
    stream: Option<LogStream>,
    retry_at: Option<Instant>,
    tx: mpsc::Sender<Message>,
}

impl Monitor {
    pub(super) fn new(tx: mpsc::Sender<Message>) -> Self {
        Self {
            stream: None,
            retry_at: None,
            tx,
        }
    }

    pub(super) fn apps(&mut self, active: bool) -> BTreeSet<Option<String>> {
        if self
            .stream
            .as_ref()
            .and_then(|stream| stream.reader.as_ref())
            .is_some_and(JoinHandle::is_finished)
        {
            self.stream = None;
        }
        if self.stream.is_none() && self.retry_at.is_none_or(|at| Instant::now() >= at) {
            self.stream = LogStream::start(self.tx.clone());
            self.retry_at = Some(Instant::now() + Duration::from_secs(30));
        }
        let Some(stream) = self.stream.as_ref().filter(|_| active) else {
            return BTreeSet::new();
        };
        let ids = stream
            .bundles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        autoreleasepool(|_| {
            ids.into_iter()
                .map(|id| {
                    let name = NSRunningApplication::runningApplicationsWithBundleIdentifier(
                        &NSString::from_str(&id),
                    )
                    .iter()
                    .find_map(|app| app.localizedName());
                    Some(name.map_or(id, |name| name.to_string()))
                })
                .collect()
        })
    }
}

type Bundles = Arc<Mutex<BTreeSet<String>>>;

struct LogStream {
    child: Child,
    reader: Option<JoinHandle<()>>,
    bundles: Bundles,
}

impl LogStream {
    fn start(tx: mpsc::Sender<Message>) -> Option<Self> {
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: geteuid has no arguments or preconditions.
        let uid = unsafe { geteuid() }.to_string();
        let mut child = Command::new("/usr/bin/log")
            .args([
                "stream",
                "--style",
                "ndjson",
                "--user",
                &uid,
                "--predicate",
                PREDICATE,
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let output = child.stdout.take().expect("piped log output");
        let bundles = Bundles::default();
        let updates = bundles.clone();
        let reader =
            match thread::Builder::new().spawn(move || read_updates(output, updates, Some(tx))) {
                Ok(reader) => reader,
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            };
        Some(Self {
            child,
            reader: Some(reader),
            bundles,
        })
    }
}

impl Drop for LogStream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn read_updates(output: impl std::io::Read, bundles: Bundles, tx: Option<mpsc::Sender<Message>>) {
    #[derive(Deserialize)]
    struct Entry {
        #[serde(rename = "eventMessage")]
        message: String,
    }
    for line in BufReader::new(output).lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<Entry>(&line) else {
            continue;
        };
        let next = bundle_ids(&entry.message).unwrap_or_default();
        let changed = {
            let mut guard = bundles.lock().unwrap_or_else(|e| e.into_inner());
            if *guard != next {
                *guard = next;
                true
            } else {
                false
            }
        };
        if changed && let Some(tx) = &tx {
            let _ = tx.send(Message::CameraChanged);
        }
    }
}

fn bundle_ids(message: &str) -> Option<BTreeSet<String>> {
    let state = message
        .strip_prefix(PREFIX)?
        .strip_prefix('[')?
        .strip_suffix(']')?;
    if state.is_empty() || state == ":" {
        return Some(BTreeSet::new());
    }
    state
        .strip_suffix(']')?
        .split("], ")
        .map(|item| {
            let (id, _) = item.split_once(": [")?;
            let id = id.trim_matches('"');
            (id.contains('.')
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c)))
            .then(|| id.to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_camera_app_changes_and_clears_the_names_on_stop() {
        let bundles = Bundles::default();
        let (tx, rx) = mpsc::channel();
        for (update, expected) in [
            (
                r#"[com.apple.PhotoBooth: ["camera-1"], us.zoom.xos: ["camera-1", "camera-2"]]"#,
                vec!["com.apple.PhotoBooth", "us.zoom.xos"],
            ),
            (r#"[us.zoom.xos: ["camera-2"]]"#, vec!["us.zoom.xos"]),
            ("[:]", vec![]),
        ] {
            let line =
                serde_json::json!({ "eventMessage": format!("{PREFIX}{update}") }).to_string();
            read_updates(line.as_bytes(), bundles.clone(), Some(tx.clone()));
            assert_eq!(
                *bundles.lock().unwrap(),
                expected.into_iter().map(str::to_owned).collect()
            );
            assert!(matches!(rx.try_recv(), Ok(Message::CameraChanged)));
        }
        let empty = serde_json::json!({ "eventMessage": format!("{PREFIX}[:]") }).to_string();
        read_updates(empty.as_bytes(), bundles, Some(tx));
        assert!(rx.try_recv().is_err());
    }
}
