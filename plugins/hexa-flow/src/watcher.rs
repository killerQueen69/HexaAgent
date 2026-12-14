//! Background filesystem watcher with file stability guard, pause zero-work mode,
//! undo suppression TTL, and non-blocking manual/dry-run sweeps.
use crate::engine::{RegexCache, evaluate_file, evaluate_single_rule, execute_matches};
use crate::history::{HistoryEntry, HistoryStore};
use crate::rules::FlowConfig;
use crate::template::{DirRoots, expand_dir_template};
use notify::{Config as NotifyConfig, Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use walkdir::WalkDir;

const STABILITY_POLL_MS: u64 = 500;
const UNDO_SUPPRESS_TTL: Duration = Duration::from_secs(5);
pub const MAX_DRY_RUN_ITEMS: usize = 100;
const MAX_PENDING_FILES: usize = 4096;

#[derive(Clone, Debug)]
pub struct DryRunItem {
    pub file: String,
    pub rule_name: String,
    pub preview: String,
}

pub enum WatcherCmd {
    ReloadConfig {
        config: FlowConfig,
        probe_folders: Vec<String>,
    },
    CheckFolderAccess(Vec<String>),
    RunNow(Option<String>),
    DryRun(Option<String>),
    UndoEntry(String),
    ClearHistory,
    Shutdown,
}

pub enum WatcherEvent {
    HistorySnapshot {
        entries: Vec<HistoryEntry>,
        last_match: Option<String>,
        banner: Option<String>,
    },
    DryRunResult {
        items: Vec<DryRunItem>,
        total_matches: usize,
    },
    FolderAccess(BTreeSet<String>),
    Notify {
        title: String,
        message: String,
    },
    ConfigReloaded(FlowConfig),
}

struct PendingFile {
    last_event: Instant,
    last_size: u64,
    stable_ticks: u32,
}

struct WatchedEntry {
    id: String,
    root: PathBuf,
    canonical_root: Option<PathBuf>,
    recursive: bool,
}

pub struct WatcherHandle {
    cmd_tx: Sender<WatcherCmd>,
    join: Option<JoinHandle<()>>,
}

impl WatcherHandle {
    pub fn spawn(
        data_dir: PathBuf,
        initial_config: FlowConfig,
        initial_history: HistoryStore,
        event_tx: Sender<WatcherEvent>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let join = thread::Builder::new()
            .name("hexaflow-watcher".into())
            .spawn(move || {
                watcher_loop(data_dir, initial_config, initial_history, cmd_rx, event_tx)
            })
            .expect("spawn watcher thread");
        Self {
            cmd_tx,
            join: Some(join),
        }
    }

    pub fn send(&self, cmd: WatcherCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn shutdown(mut self) {
        let _ = self.cmd_tx.send(WatcherCmd::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

enum LoopMsg {
    Cmd(WatcherCmd),
    FsPath(PathBuf),
    ConfigFileChanged,
}

fn watcher_loop(
    data_dir: PathBuf,
    mut config: FlowConfig,
    mut history: HistoryStore,
    cmd_rx: Receiver<WatcherCmd>,
    event_tx: Sender<WatcherEvent>,
) {
    let roots = DirRoots::system();
    let (mux_tx, mux_rx) = mpsc::channel::<LoopMsg>();

    // Forward commands from main thread into the single mux channel so idle blocks on recv() (0% CPU).
    let cmd_mux = mux_tx.clone();
    thread::Builder::new()
        .name("hexaflow-cmd-fwd".into())
        .spawn(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                let is_shutdown = matches!(cmd, WatcherCmd::Shutdown);
                if cmd_mux.send(LoopMsg::Cmd(cmd)).is_err() || is_shutdown {
                    break;
                }
            }
        })
        .ok();

    let mut watcher: Option<RecommendedWatcher> = None;
    let mut watched_entries: Vec<WatchedEntry> = Vec::new();
    let mut denied_folders: BTreeSet<String> = BTreeSet::new();
    let mut pending: HashMap<PathBuf, PendingFile> = HashMap::new();
    let mut suppress: HashMap<PathBuf, Instant> = HashMap::new();
    let mut regex_cache = RegexCache::default();

    // Watch data_dir/config.toml so external edits (e.g. `hexa-flow --mcp`) hot-reload live.
    let _config_watcher = {
        let tx = mux_tx.clone();
        RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                if let Ok(ev) = res
                    && ev.paths.iter().any(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.eq_ignore_ascii_case("config.toml"))
                    })
                {
                    let _ = tx.send(LoopMsg::ConfigFileChanged);
                }
            },
            NotifyConfig::default(),
        )
        .ok()
        .and_then(|mut w| {
            let _ = fs::create_dir_all(&data_dir);
            w.watch(&data_dir, RecursiveMode::NonRecursive).ok()?;
            Some(w)
        })
    };

    rebuild_watcher(
        &config,
        &roots,
        &mux_tx,
        &mut watcher,
        &mut watched_entries,
        &mut denied_folders,
        &BTreeSet::new(),
    );
    if !denied_folders.is_empty() {
        let _ = event_tx.send(WatcherEvent::FolderAccess(denied_folders.clone()));
    }

    loop {
        let msg = if pending.is_empty() || config.paused {
            match mux_rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            }
        } else {
            match mux_rx.recv_timeout(Duration::from_millis(STABILITY_POLL_MS)) {
                Ok(m) => Some(m),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };

        if let Some(m) = msg {
            match m {
                LoopMsg::Cmd(WatcherCmd::Shutdown) => break,
                LoopMsg::ConfigFileChanged => {
                    if let Ok(next_cfg) = FlowConfig::load(&data_dir)
                        && next_cfg != config
                    {
                        let was_paused = config.paused;
                        let cap_changed = config.history_limit != next_cfg.history_limit;
                        config = next_cfg;
                        regex_cache.clear();
                        let prev_denied = denied_folders.clone();
                        prune_denied_folders(&config, &mut denied_folders);
                        if cap_changed {
                            history.set_cap(config.history_limit);
                            let _ = history.save(&data_dir);
                            let _ = event_tx.send(WatcherEvent::HistorySnapshot {
                                entries: history.entries.clone(),
                                last_match: None,
                                banner: None,
                            });
                        }
                        if config.paused {
                            pending.clear();
                            pending.shrink_to_fit();
                            watcher = None;
                            watched_entries.clear();
                        } else if was_paused
                            || watcher.is_none()
                            || folders_changed(&config, &roots, &watched_entries, &denied_folders)
                        {
                            rebuild_watcher(
                                &config,
                                &roots,
                                &mux_tx,
                                &mut watcher,
                                &mut watched_entries,
                                &mut denied_folders,
                                &BTreeSet::new(),
                            );
                        }
                        if denied_folders != prev_denied {
                            let _ =
                                event_tx.send(WatcherEvent::FolderAccess(denied_folders.clone()));
                        }
                        let _ = event_tx.send(WatcherEvent::ConfigReloaded(config.clone()));
                    }
                }
                LoopMsg::Cmd(WatcherCmd::ReloadConfig {
                    config: next_cfg,
                    probe_folders,
                }) => {
                    let was_paused = config.paused;
                    let cap_changed = config.history_limit != next_cfg.history_limit;
                    config = next_cfg;
                    let prev_denied = denied_folders.clone();
                    prune_denied_folders(&config, &mut denied_folders);
                    let probed = probe_requested_folders(
                        &config,
                        &roots,
                        &probe_folders,
                        &mut denied_folders,
                    );
                    if cap_changed {
                        history.set_cap(config.history_limit);
                        let _ = history.save(&data_dir);
                        let _ = event_tx.send(WatcherEvent::HistorySnapshot {
                            entries: history.entries.clone(),
                            last_match: None,
                            banner: None,
                        });
                    }
                    if config.paused {
                        pending.clear();
                        pending.shrink_to_fit();
                        regex_cache.clear();
                        watcher = None;
                        watched_entries.clear();
                    } else if was_paused
                        || watcher.is_none()
                        || folders_changed(&config, &roots, &watched_entries, &denied_folders)
                    {
                        rebuild_watcher(
                            &config,
                            &roots,
                            &mux_tx,
                            &mut watcher,
                            &mut watched_entries,
                            &mut denied_folders,
                            &probed,
                        );
                    }
                    if denied_folders != prev_denied || !probed.is_empty() {
                        let _ = event_tx.send(WatcherEvent::FolderAccess(denied_folders.clone()));
                    }
                    // Rebuild regex cache lazily on next file event.
                    regex_cache.clear();
                }
                LoopMsg::Cmd(WatcherCmd::CheckFolderAccess(target_ids)) => {
                    prune_denied_folders(&config, &mut denied_folders);
                    let targets: Vec<String> = if target_ids.is_empty() {
                        config
                            .watched_folders
                            .iter()
                            .filter(|f| f.enabled || denied_folders.contains(&f.id))
                            .map(|f| f.id.clone())
                            .collect()
                    } else {
                        target_ids
                    };
                    let probed =
                        probe_requested_folders(&config, &roots, &targets, &mut denied_folders);
                    if !config.paused
                        && (watcher.is_none()
                            || folders_changed(&config, &roots, &watched_entries, &denied_folders))
                    {
                        rebuild_watcher(
                            &config,
                            &roots,
                            &mux_tx,
                            &mut watcher,
                            &mut watched_entries,
                            &mut denied_folders,
                            &probed,
                        );
                    }
                    let _ = event_tx.send(WatcherEvent::FolderAccess(denied_folders.clone()));
                }
                LoopMsg::Cmd(WatcherCmd::RunNow(only_rule_id)) => {
                    let mut total_actions = 0usize;
                    let mut last_match = None;
                    let target_rule = only_rule_id
                        .as_deref()
                        .and_then(|rid| config.rules.iter().find(|r| r.id == rid).cloned());
                    let scope_folder = target_rule.as_ref().and_then(|r| r.folder_id.as_deref());
                    let files =
                        collect_folder_files(&config, &roots, scope_folder, target_rule.is_some());

                    for (folder_id, file_path) in files {
                        if is_suppressed(&file_path, &mut suppress) {
                            continue;
                        }
                        let planned = if let Some(rule) = &target_rule {
                            evaluate_single_rule(
                                &file_path,
                                Some(&folder_id),
                                rule,
                                &config,
                                &roots,
                                &mut regex_cache,
                            )
                            .into_iter()
                            .collect()
                        } else {
                            evaluate_file(
                                &file_path,
                                Some(&folder_id),
                                &config,
                                &roots,
                                &mut regex_cache,
                            )
                        };
                        if !planned.is_empty() {
                            let entries = execute_matches(
                                &planned,
                                &roots,
                                &mut history,
                                |title, message| {
                                    let _ = event_tx.send(WatcherEvent::Notify { title, message });
                                },
                            );
                            total_actions += entries.len();
                            if let Some(first) = entries.first() {
                                last_match =
                                    Some(format!("{}: {}", first.rule_name, first.summary));
                            }
                        }
                    }
                    let _ = history.save(&data_dir);
                    let label = target_rule
                        .as_ref()
                        .map(|r| format!("Rule '{}'", r.name))
                        .unwrap_or_else(|| "Run all rules".into());
                    let banner = if total_actions == 0 {
                        Some(format!("{label}: no matching files found."))
                    } else {
                        Some(format!("{label}: {total_actions} action(s) executed."))
                    };
                    let _ = event_tx.send(WatcherEvent::HistorySnapshot {
                        entries: history.entries.clone(),
                        last_match,
                        banner,
                    });
                }
                LoopMsg::Cmd(WatcherCmd::DryRun(only_rule_id)) => {
                    let mut report = Vec::new();
                    let mut total_matches = 0usize;
                    let target_rule = only_rule_id
                        .as_deref()
                        .and_then(|rid| config.rules.iter().find(|r| r.id == rid).cloned());
                    let scope_folder = target_rule.as_ref().and_then(|r| r.folder_id.as_deref());
                    let files =
                        collect_folder_files(&config, &roots, scope_folder, target_rule.is_some());

                    for (folder_id, file_path) in files {
                        let planned: Vec<_> = if let Some(rule) = &target_rule {
                            evaluate_single_rule(
                                &file_path,
                                Some(&folder_id),
                                rule,
                                &config,
                                &roots,
                                &mut regex_cache,
                            )
                            .into_iter()
                            .collect()
                        } else {
                            evaluate_file(
                                &file_path,
                                Some(&folder_id),
                                &config,
                                &roots,
                                &mut regex_cache,
                            )
                        };
                        for m in planned {
                            total_matches = total_matches.saturating_add(1);
                            if report.len() < MAX_DRY_RUN_ITEMS {
                                let preview = m
                                    .actions
                                    .iter()
                                    .map(|a| a.preview.as_str())
                                    .collect::<Vec<_>>()
                                    .join(" · ");
                                report.push(DryRunItem {
                                    file: file_path
                                        .file_name()
                                        .map(|s| s.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| file_path.display().to_string()),
                                    rule_name: m.rule_name,
                                    preview,
                                });
                            }
                        }
                    }
                    let _ = event_tx.send(WatcherEvent::DryRunResult {
                        items: report,
                        total_matches,
                    });
                }
                LoopMsg::Cmd(WatcherCmd::UndoEntry(id)) => {
                    let banner = match history.undo_entry(&id, |p| {
                        suppress.insert(p.to_path_buf(), Instant::now() + UNDO_SUPPRESS_TTL);
                    }) {
                        Ok(msg) => {
                            let _ = history.save(&data_dir);
                            Some(msg)
                        }
                        Err(err) => Some(format!("Undo failed: {err}")),
                    };
                    let _ = event_tx.send(WatcherEvent::HistorySnapshot {
                        entries: history.entries.clone(),
                        last_match: None,
                        banner,
                    });
                }
                LoopMsg::Cmd(WatcherCmd::ClearHistory) => {
                    history.clear();
                    let _ = history.save(&data_dir);
                    let _ = event_tx.send(WatcherEvent::HistorySnapshot {
                        entries: history.entries.clone(),
                        last_match: None,
                        banner: Some("Activity log cleared.".into()),
                    });
                }
                LoopMsg::FsPath(path) => {
                    if config.paused || is_suppressed(&path, &mut suppress) {
                        continue;
                    }
                    if path.is_file()
                        && (pending.len() < MAX_PENDING_FILES || pending.contains_key(&path))
                    {
                        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        pending.insert(
                            path,
                            PendingFile {
                                last_event: Instant::now(),
                                last_size: size,
                                stable_ticks: 0,
                            },
                        );
                    }
                }
            }
        }

        if config.paused || pending.is_empty() {
            continue;
        }

        let debounce = Duration::from_millis(config.debounce_ms);
        let now = Instant::now();
        let mut ready = Vec::new();
        let mut gone = Vec::new();

        for (path, st) in &mut pending {
            if !path.is_file() {
                gone.push(path.clone());
                continue;
            }
            if now.duration_since(st.last_event) < debounce {
                continue;
            }
            let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            if size == st.last_size {
                st.stable_ticks = st.stable_ticks.saturating_add(1);
            } else {
                st.last_size = size;
                st.stable_ticks = 0;
                st.last_event = now;
            }
            if st.stable_ticks >= config.stability_checks {
                ready.push(path.clone());
            }
        }

        for p in gone {
            pending.remove(&p);
        }

        let mut changed = false;
        let mut last_match = None;
        for path in ready {
            pending.remove(&path);
            if is_suppressed(&path, &mut suppress) || !path.is_file() {
                continue;
            }
            let Some(folder_id) = folder_id_for_path(&path, &watched_entries) else {
                continue;
            };
            let planned = evaluate_file(&path, Some(&folder_id), &config, &roots, &mut regex_cache);
            if !planned.is_empty() {
                let entries = execute_matches(&planned, &roots, &mut history, |title, message| {
                    let _ = event_tx.send(WatcherEvent::Notify { title, message });
                });
                if let Some(first) = entries.first() {
                    last_match = Some(format!("{}: {}", first.rule_name, first.summary));
                }
                changed = true;
            }
        }

        if pending.is_empty() && pending.capacity() > 64 {
            pending.shrink_to_fit();
        }
        if !suppress.is_empty() {
            let now_s = Instant::now();
            suppress.retain(|_, exp| *exp > now_s);
            if suppress.is_empty() && suppress.capacity() > 64 {
                suppress.shrink_to_fit();
            }
        }

        if changed {
            let _ = history.save(&data_dir);
            let _ = event_tx.send(WatcherEvent::HistorySnapshot {
                entries: history.entries.clone(),
                last_match,
                banner: None,
            });
        }
    }
}

/// Trigger OS folder-access check (and macOS TCC consent prompt on first access)
/// by opening the directory with `read_dir` and reading at most one entry.
pub fn probe_dir_access(path: &Path) -> bool {
    match probe_single_dir(path) {
        Ok(allowed) => allowed,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let Some(anc) = path.ancestors().skip(1).find(|p| p.is_dir()) else {
                return true;
            };
            probe_single_dir(anc).unwrap_or(true)
        }
        Err(_) => true,
    }
}

fn probe_single_dir(path: &Path) -> io::Result<bool> {
    match fs::read_dir(path) {
        Ok(mut rd) => match rd.next() {
            Some(Err(err)) if err.kind() == io::ErrorKind::PermissionDenied => Ok(false),
            _ => Ok(true),
        },
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => Ok(false),
        Err(err) => Err(err),
    }
}

fn prune_denied_folders(config: &FlowConfig, denied: &mut BTreeSet<String>) {
    denied.retain(|id| config.watched_folders.iter().any(|f| &f.id == id));
}

fn probe_requested_folders(
    config: &FlowConfig,
    roots: &DirRoots,
    folder_ids: &[String],
    denied: &mut BTreeSet<String>,
) -> BTreeSet<String> {
    let mut probed = BTreeSet::new();
    for id in folder_ids {
        if !probed.insert(id.clone()) {
            continue;
        }
        let Some(folder) = config.watched_folders.iter().find(|f| &f.id == id) else {
            continue;
        };
        let root = expand_dir_template(&folder.path, roots);
        if probe_dir_access(&root) {
            denied.remove(&folder.id);
        } else {
            denied.insert(folder.id.clone());
        }
    }
    probed
}

fn folders_changed(
    config: &FlowConfig,
    roots: &DirRoots,
    current: &[WatchedEntry],
    denied: &BTreeSet<String>,
) -> bool {
    let desired: Vec<(String, PathBuf, bool)> = config
        .watched_folders
        .iter()
        .filter(|f| f.enabled && !denied.contains(&f.id))
        .map(|f| {
            (
                f.id.clone(),
                expand_dir_template(&f.path, roots),
                f.recursive,
            )
        })
        .collect();
    if desired.len() != current.len() {
        return true;
    }
    desired
        .iter()
        .zip(current.iter())
        .any(|((id, root, rec), cur)| id != &cur.id || root != &cur.root || rec != &cur.recursive)
}

fn rebuild_watcher(
    config: &FlowConfig,
    roots: &DirRoots,
    mux_tx: &Sender<LoopMsg>,
    watcher: &mut Option<RecommendedWatcher>,
    entries: &mut Vec<WatchedEntry>,
    denied: &mut BTreeSet<String>,
    already_probed: &BTreeSet<String>,
) {
    *watcher = None;
    entries.clear();
    if config.paused {
        return;
    }
    let tx = mux_tx.clone();
    let Ok(mut w) = RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            if let Ok(ev) = res {
                for path in ev.paths {
                    let _ = tx.send(LoopMsg::FsPath(path));
                }
            }
        },
        NotifyConfig::default(),
    ) else {
        return;
    };

    for folder in &config.watched_folders {
        if !folder.enabled {
            continue;
        }
        let root = expand_dir_template(&folder.path, roots);
        if !already_probed.contains(&folder.id) {
            if probe_dir_access(&root) {
                denied.remove(&folder.id);
            } else {
                denied.insert(folder.id.clone());
            }
        }
        if denied.contains(&folder.id) || !root.is_dir() {
            continue;
        }
        let mode = if folder.recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        if w.watch(&root, mode).is_ok() {
            let canonical_root = fs::canonicalize(&root).ok().filter(|c| c != &root);
            entries.push(WatchedEntry {
                id: folder.id.clone(),
                root,
                canonical_root,
                recursive: folder.recursive,
            });
        }
    }

    if !entries.is_empty() {
        *watcher = Some(w);
    }
}

fn path_matches_root(path: &Path, root: &Path, recursive: bool) -> bool {
    if recursive {
        path.starts_with(root)
    } else {
        path.parent() == Some(root)
    }
}

fn folder_id_for_path(path: &Path, entries: &[WatchedEntry]) -> Option<String> {
    for e in entries {
        if path_matches_root(path, &e.root, e.recursive)
            || e.canonical_root
                .as_deref()
                .is_some_and(|c| path_matches_root(path, c, e.recursive))
        {
            return Some(e.id.clone());
        }
    }
    None
}

pub(crate) fn collect_folder_files(
    config: &FlowConfig,
    roots: &DirRoots,
    only_folder_id: Option<&str>,
    include_disabled_folder: bool,
) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for folder in &config.watched_folders {
        if let Some(target_id) = only_folder_id
            && folder.id != target_id
        {
            continue;
        }
        if !folder.enabled && !include_disabled_folder {
            continue;
        }
        let root = expand_dir_template(&folder.path, roots);
        if !root.is_dir() {
            continue;
        }
        if folder.recursive {
            for entry in WalkDir::new(&root).into_iter().flatten() {
                if entry.file_type().is_file() {
                    out.push((folder.id.clone(), entry.into_path()));
                }
            }
        } else if let Ok(rd) = fs::read_dir(&root) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_file() {
                    out.push((folder.id.clone(), p));
                }
            }
        }
    }
    out
}

fn is_suppressed(path: &Path, map: &mut HashMap<PathBuf, Instant>) -> bool {
    let now = Instant::now();
    map.retain(|_, exp| *exp > now);
    map.contains_key(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_id_matches_canonical_symlink_root() {
        let entries = vec![WatchedEntry {
            id: "wf1".into(),
            root: PathBuf::from("/var/folders/test/drop"),
            canonical_root: Some(PathBuf::from("/private/var/folders/test/drop")),
            recursive: true,
        }];
        assert_eq!(
            folder_id_for_path(Path::new("/private/var/folders/test/drop/a.pdf"), &entries)
                .as_deref(),
            Some("wf1")
        );
        assert_eq!(
            folder_id_for_path(Path::new("/var/folders/test/drop/sub/b.txt"), &entries).as_deref(),
            Some("wf1")
        );
    }
}
