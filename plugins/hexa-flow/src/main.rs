//! HexaFlow — Cross-platform IF-THEN file automation sidecar plugin for HexaAgent.
//! Zero async runtime (`std::thread` + `std::sync::mpsc`) for minimal idle RSS (~3-6 MB).
mod engine;
mod history;
mod mcp;
mod media;
mod pdf;
mod protocol;
mod rules;
mod template;
mod ui;
mod watcher;

use anyhow::Result;
use chrono::Local;
use history::{HistoryEntry, HistoryStore};
use protocol::{
    HaEntityKind, HaEntitySpec, HostMessage, MAX_LINE_BYTES, PROTOCOL_VERSION, PluginMessage,
    PluginTrayItem, Tone, read_bounded_line, write_message,
};
use rules::{
    CollisionPolicy, Condition, ConditionKind, FlowConfig, MatchMode, MediaKind, NameMatchOp,
    PdfPageOp, PlatformOs, Rule, RuleAction, SizeAgeOp, WatchedFolder, export_bundle_json,
    import_bundle_str, merge_bundle, next_id, parse_extensions_csv, validate_rule_regexes,
    write_atomic,
};
use std::fs;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use template::{DirRoots, expand_dir_template};
use ui::{
    ALL_FOLDERS_KEY, EditingRule, LeaveTarget, NoticeBanner, UiState, ViewTab, build_ui,
    parse_args_line,
};
use watcher::{DryRunItem, WatcherCmd, WatcherEvent, WatcherHandle};

const NOTICE_TTL: Duration = Duration::from_secs(6);
const ERROR_NOTICE_TTL: Duration = Duration::from_secs(10);
const DRY_RUN_TTL: Duration = Duration::from_secs(15);

/// On macOS, `xzone_malloc` retains freed >=16 KB buffers in `Malloc Small` slabs and ignores
/// `malloc_zone_pressure_relief`. Routing page-sized+ allocations directly through `mmap`/`munmap`
/// returns burst buffers (PDF scans, JSON UI payloads, watcher snapshots) to the kernel immediately.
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
                // Anonymous mmap pages are guaranteed zero-initialized by the kernel.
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

enum AppEvent {
    Host(HostMessage),
    Watcher(WatcherEvent),
    StdinClosed,
}

#[derive(Default)]
struct SyncFlags {
    global: bool,
    ha_register: bool,
}

struct AppState {
    data_dir: PathBuf,
    cfg: FlowConfig,
    history: Vec<HistoryEntry>,
    last_match: String,
    ui: UiState,
    watcher: Option<WatcherHandle>,
    roots: DirRoots,
    notice_expires: Option<Instant>,
    dry_run_expires: Option<Instant>,
}

impl AppState {
    fn new(data_dir: PathBuf, cfg: FlowConfig, history: Vec<HistoryEntry>) -> Self {
        let mut ui = UiState::default();
        ui.ensure_selection(&cfg);
        Self {
            data_dir,
            cfg,
            history,
            last_match: "Idle".into(),
            ui,
            watcher: None,
            roots: DirRoots::system(),
            notice_expires: None,
            dry_run_expires: None,
        }
    }

    fn set_notice(&mut self, notice: NoticeBanner) {
        let ttl = match notice.tone {
            Tone::Error | Tone::Warn => ERROR_NOTICE_TTL,
            _ => NOTICE_TTL,
        };
        self.ui.notice = Some(notice);
        self.notice_expires = Some(Instant::now() + ttl);
    }

    fn clear_notice(&mut self) {
        self.ui.notice = None;
        self.notice_expires = None;
    }

    fn set_dry_run_results(&mut self, items: Vec<DryRunItem>, total_matches: usize) {
        self.ui.dry_run_results = items;
        self.ui.dry_run_total = total_matches;
        self.ui.dry_run_ran = true;
        self.dry_run_expires = Some(Instant::now() + DRY_RUN_TTL);
    }

    fn clear_dry_run(&mut self) {
        self.ui.dry_run_ran = false;
        self.ui.dry_run_results.clear();
        self.ui.dry_run_results.shrink_to_fit();
        self.ui.dry_run_total = 0;
        self.ui.dry_run_label.clear();
        self.dry_run_expires = None;
    }

    fn next_expiry(&self) -> Option<Instant> {
        match (self.notice_expires, self.dry_run_expires) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn expire_timers(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if self.notice_expires.is_some_and(|dl| now >= dl) {
            self.clear_notice();
            changed = true;
        }
        if self.dry_run_expires.is_some_and(|dl| now >= dl) {
            self.clear_dry_run();
            changed = true;
        }
        changed
    }

    fn save_and_reload(&mut self) {
        self.save_and_reload_and_probe(Vec::new());
    }

    fn save_and_reload_and_probe(&mut self, probe_folders: Vec<String>) {
        self.cfg.normalize();
        if let Err(err) = self.cfg.save(&self.data_dir) {
            self.set_notice(NoticeBanner {
                tone: Tone::Error,
                title: "Could not save configuration".into(),
                detail: format!("{err}"),
            });
        }
        if let Some(w) = &self.watcher {
            w.send(WatcherCmd::ReloadConfig {
                config: self.cfg.clone(),
                probe_folders,
            });
        }
    }

    fn request_folder_access(&self, folder_ids: Vec<String>) {
        if let Some(w) = &self.watcher {
            w.send(WatcherCmd::CheckFolderAccess(folder_ids));
        }
    }

    fn editing_draft_mut(&mut self) -> Option<&mut Rule> {
        let ed = self.ui.editing.as_mut()?;
        ed.pending_leave = None;
        Some(&mut ed.draft)
    }

    fn commit_editing_draft(&mut self) -> bool {
        let Some(ed) = self.ui.editing.as_mut() else {
            return false;
        };
        if let Err(err) = validate_rule_regexes(&ed.draft) {
            self.set_notice(NoticeBanner {
                tone: Tone::Error,
                title: "Invalid regex pattern".into(),
                detail: format!("{err}"),
            });
            return false;
        }
        let saved = ed.draft.clone();
        if let Some(existing) = self.cfg.rules.iter_mut().find(|r| r.id == saved.id) {
            *existing = saved.clone();
        } else {
            self.cfg.rules.push(saved.clone());
        }
        self.ui.selected_rule = Some(saved.id.clone());
        ed.original = Some(saved);
        ed.pending_leave = None;
        self.save_and_reload();
        true
    }

    fn apply_leave_target(&mut self, target: LeaveTarget) {
        self.ui.editing = None;
        match target {
            LeaveTarget::RulesList => self.ui.tab = ViewTab::Rules,
            LeaveTarget::Tab(tab) => self.ui.tab = tab,
        }
        self.ui.ensure_selection(&self.cfg);
    }

    fn request_leave_editor(&mut self, target: LeaveTarget) {
        if let Some(ed) = self.ui.editing.as_mut()
            && ed.is_dirty()
        {
            ed.pending_leave = Some(target);
            return;
        }
        self.apply_leave_target(target);
    }
}

/// Compact native menu bar row: "HexaFlow" on the left, pause/play glyph flush right.
pub fn build_tray_item(cfg: &FlowConfig) -> PluginTrayItem {
    let n = cfg.enabled_rules_count();
    if n == 0 {
        PluginTrayItem {
            label: "HexaFlow".into(),
            right_label: None,
            enabled: false,
            action_id: None,
        }
    } else if cfg.paused {
        PluginTrayItem {
            label: "HexaFlow".into(),
            right_label: Some("\u{25B6}\u{FE0E}".into()),
            enabled: true,
            action_id: Some("tray_toggle_pause".into()),
        }
    } else {
        PluginTrayItem {
            label: "HexaFlow".into(),
            right_label: Some("\u{23F8}\u{FE0E}".into()),
            enabled: true,
            action_id: Some("tray_toggle_pause".into()),
        }
    }
}

pub fn build_status_msg(cfg: &FlowConfig) -> PluginMessage {
    let active_rules = cfg.enabled_rules_count();
    let active_folders = cfg.enabled_folders_count();
    if cfg.paused {
        PluginMessage::Status {
            badge: "Paused".into(),
            tone: Tone::Warn,
            detail: format!("Paused ({active_rules} active rule(s))"),
        }
    } else if active_rules == 0 {
        PluginMessage::Status {
            badge: "Idle".into(),
            tone: Tone::Neutral,
            detail: "No active rules".into(),
        }
    } else {
        PluginMessage::Status {
            badge: "Running".into(),
            tone: Tone::Ok,
            detail: format!("{active_rules} rule(s) · {active_folders} folder(s)"),
        }
    }
}

pub fn ha_status_text(cfg: &FlowConfig) -> String {
    let n = cfg.enabled_rules_count();
    if cfg.paused {
        format!("Paused ({n} rules)")
    } else if n == 0 {
        "Idle (0 rules)".into()
    } else {
        format!("Running ({n} rules)")
    }
}

pub fn ha_switch_state(cfg: &FlowConfig) -> &'static str {
    if cfg.paused { "off" } else { "on" }
}

pub fn build_ha_entities(cfg: &FlowConfig, last_match: &str) -> Vec<HaEntitySpec> {
    let mut entities = Vec::new();
    if cfg.ha_expose_switch {
        entities.push(HaEntitySpec {
            id: "rules_active".into(),
            kind: HaEntityKind::Switch,
            name: "HexaFlow Rules".into(),
            icon: Some("mdi:file-cog".into()),
            state: Some(ha_switch_state(cfg).into()),
        });
    }
    if cfg.ha_expose_status {
        entities.push(HaEntitySpec {
            id: "status".into(),
            kind: HaEntityKind::Sensor,
            name: "HexaFlow Status".into(),
            icon: Some("mdi:folder-sync".into()),
            state: Some(ha_status_text(cfg)),
        });
    }
    if cfg.ha_expose_last_match {
        entities.push(HaEntitySpec {
            id: "last_match".into(),
            kind: HaEntityKind::Sensor,
            name: "HexaFlow Last Match".into(),
            icon: Some("mdi:file-check".into()),
            state: Some(last_match.to_owned()),
        });
    }
    entities
}

fn emit_ha_register<W: Write>(out: &mut W, app: &AppState) {
    let _ = write_message(
        out,
        &PluginMessage::HaRegister {
            entities: build_ha_entities(&app.cfg, &app.last_match),
            plugin_switch: app.cfg.ha_expose_plugin_switch,
        },
    );
}

fn emit_all_sync_state<W: Write>(out: &mut W, app: &AppState) {
    let _ = write_message(out, &build_status_msg(&app.cfg));
    let _ = write_message(
        out,
        &PluginMessage::Tray {
            item: Some(build_tray_item(&app.cfg)),
        },
    );
    if app.cfg.ha_expose_switch {
        let _ = write_message(
            out,
            &PluginMessage::HaState {
                id: "rules_active".into(),
                state: ha_switch_state(&app.cfg).into(),
            },
        );
    }
    if app.cfg.ha_expose_status {
        let _ = write_message(
            out,
            &PluginMessage::HaState {
                id: "status".into(),
                state: ha_status_text(&app.cfg),
            },
        );
    }
    let _ = write_message(
        out,
        &PluginMessage::Ui {
            doc: build_ui(&app.cfg, &app.history, &app.ui),
        },
    );
}

enum CliMode {
    Mcp {
        data_dir: Option<PathBuf>,
    },
    Cli {
        data_dir: Option<PathBuf>,
        tool: Option<String>,
        args_json: Option<String>,
    },
}

fn parse_cli_mode() -> Option<CliMode> {
    let mut args = std::env::args().skip(1);
    let mut mcp_mode = false;
    let mut cli_mode = false;
    let mut data_dir = None;
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--mcp" {
            mcp_mode = true;
        } else if arg == "--data-dir" {
            data_dir = args.next().map(PathBuf::from);
        } else if let Some(val) = arg.strip_prefix("--data-dir=") {
            data_dir = Some(PathBuf::from(val));
        } else if !cli_mode && positional.is_empty() && arg == "cli" {
            cli_mode = true;
        } else {
            positional.push(arg);
        }
    }
    if mcp_mode {
        Some(CliMode::Mcp { data_dir })
    } else if cli_mode {
        let mut iter = positional.into_iter();
        Some(CliMode::Cli {
            data_dir,
            tool: iter.next(),
            args_json: iter.next(),
        })
    } else {
        None
    }
}

fn main() -> Result<()> {
    match parse_cli_mode() {
        Some(CliMode::Mcp { data_dir }) => {
            return mcp::run_stdio(mcp::resolve_data_dir(data_dir));
        }
        Some(CliMode::Cli {
            data_dir,
            tool,
            args_json,
        }) => {
            return mcp::run_cli(mcp::resolve_data_dir(data_dir), tool, args_json);
        }
        None => {}
    }

    let (ev_tx, ev_rx) = mpsc::channel::<AppEvent>();

    let stdin_tx = ev_tx.clone();
    thread::Builder::new()
        .name("hexaflow-stdin".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut reader = BufReader::new(io::stdin().lock());
            loop {
                match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
                    Ok(Some(line)) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        if let Ok(msg) = serde_json::from_str::<HostMessage>(&line)
                            && stdin_tx.send(AppEvent::Host(msg)).is_err()
                        {
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = stdin_tx.send(AppEvent::StdinClosed);
                        break;
                    }
                    Err(err) => {
                        eprintln!("hexaflow stdin read error: {err:#}");
                    }
                }
            }
        })?;

    let mut stdout = BufWriter::new(io::stdout().lock());
    let mut app: Option<AppState> = None;

    loop {
        let next_ev = match app.as_ref().and_then(AppState::next_expiry) {
            Some(deadline) => {
                match ev_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(ev) => Some(ev),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            None => match ev_rx.recv() {
                Ok(ev) => Some(ev),
                Err(_) => break,
            },
        };
        let Some(event) = next_ev else {
            if let Some(state) = app.as_mut()
                && state.expire_timers(Instant::now())
            {
                let _ = write_message(
                    &mut stdout,
                    &PluginMessage::Ui {
                        doc: build_ui(&state.cfg, &state.history, &state.ui),
                    },
                );
            }
            continue;
        };
        if let Some(state) = app.as_mut() {
            state.expire_timers(Instant::now());
        }
        match event {
            AppEvent::StdinClosed => break,
            AppEvent::Host(HostMessage::Shutdown) => break,
            AppEvent::Host(HostMessage::Init { data_dir, .. }) => {
                let dir = PathBuf::from(data_dir);
                let _ = fs::create_dir_all(&dir);
                let cfg = FlowConfig::load(&dir).unwrap_or_default();
                let history_store = HistoryStore::load(&dir, cfg.history_limit);
                let mut state =
                    AppState::new(dir.clone(), cfg.clone(), history_store.entries.clone());

                let main_tx = ev_tx.clone();
                let handle = WatcherHandle::spawn(dir, cfg, history_store, move |wev| {
                    let _ = main_tx.send(AppEvent::Watcher(wev));
                });
                state.watcher = Some(handle);

                let _ = write_message(
                    &mut stdout,
                    &PluginMessage::Ready {
                        protocol: PROTOCOL_VERSION,
                        status: ha_status_text(&state.cfg),
                    },
                );
                emit_ha_register(&mut stdout, &state);
                emit_all_sync_state(&mut stdout, &state);
                app = Some(state);
            }
            AppEvent::Host(msg) => {
                if let Some(state) = app.as_mut() {
                    let sync = handle_host_message(state, msg);
                    if sync.ha_register {
                        emit_ha_register(&mut stdout, state);
                    }
                    if sync.global {
                        emit_all_sync_state(&mut stdout, state);
                    } else {
                        let _ = write_message(
                            &mut stdout,
                            &PluginMessage::Ui {
                                doc: build_ui(&state.cfg, &state.history, &state.ui),
                            },
                        );
                    }
                }
            }
            AppEvent::Watcher(wev) => {
                if let Some(state) = app.as_mut() {
                    match wev {
                        WatcherEvent::HistorySnapshot {
                            entries,
                            last_match,
                            banner,
                        } => {
                            state.history = entries;
                            if let Some(lm) = last_match {
                                state.last_match = lm.clone();
                                if state.cfg.ha_expose_last_match {
                                    let _ = write_message(
                                        &mut stdout,
                                        &PluginMessage::HaState {
                                            id: "last_match".into(),
                                            state: lm,
                                        },
                                    );
                                }
                            }
                            if let Some(text) = banner {
                                let tone = if text.starts_with("Undo failed") {
                                    Tone::Error
                                } else {
                                    Tone::Ok
                                };
                                state.set_notice(NoticeBanner {
                                    tone,
                                    title: text,
                                    detail: String::new(),
                                });
                            }
                            let _ = write_message(
                                &mut stdout,
                                &PluginMessage::Ui {
                                    doc: build_ui(&state.cfg, &state.history, &state.ui),
                                },
                            );
                        }
                        WatcherEvent::DryRunResult {
                            items,
                            total_matches,
                        } => {
                            state.set_dry_run_results(items, total_matches);
                            let _ = write_message(
                                &mut stdout,
                                &PluginMessage::Ui {
                                    doc: build_ui(&state.cfg, &state.history, &state.ui),
                                },
                            );
                        }
                        WatcherEvent::FolderAccess(denied) => {
                            state.ui.denied_folders = denied;
                            let _ = write_message(
                                &mut stdout,
                                &PluginMessage::Ui {
                                    doc: build_ui(&state.cfg, &state.history, &state.ui),
                                },
                            );
                        }
                        WatcherEvent::Notify { title, message } => {
                            let _ = write_message(
                                &mut stdout,
                                &PluginMessage::Notify {
                                    id: next_id("notif"),
                                    title,
                                    message,
                                    sound: true,
                                    actions: Vec::new(),
                                },
                            );
                        }
                        WatcherEvent::ConfigReloaded(next_cfg) => {
                            state.cfg = next_cfg;
                            state.ui.ensure_selection(&state.cfg);
                            emit_ha_register(&mut stdout, state);
                            emit_all_sync_state(&mut stdout, state);
                        }
                    }
                }
            }
        }
    }

    if let Some(mut state) = app
        && let Some(w) = state.watcher.take()
    {
        w.shutdown();
    }
    Ok(())
}

fn handle_host_message(app: &mut AppState, msg: HostMessage) -> SyncFlags {
    let mut flags = SyncFlags::default();
    match msg {
        HostMessage::HaCommand { id, payload } => {
            if id == "rules_active" {
                let want_active = matches!(
                    payload.trim().to_ascii_uppercase().as_str(),
                    "ON" | "TRUE" | "1"
                );
                app.cfg.paused = !want_active;
                app.save_and_reload();
                flags.global = true;
            }
        }
        HostMessage::Action { id } => {
            flags.global = handle_action(app, &id);
        }
        HostMessage::Toggle { id, value } => {
            flags = handle_toggle(app, &id, value);
        }
        HostMessage::Input { id, value } => {
            handle_input(app, &id, value);
        }
        HostMessage::Select { id, value } => {
            handle_select(app, &id, value);
        }
        HostMessage::PickedPaths { id, paths } => {
            flags.global = handle_picked_paths(app, &id, paths);
        }
        _ => {}
    }
    flags
}

fn handle_action(app: &mut AppState, id: &str) -> bool {
    match id {
        "toggle_pause" | "tray_toggle_pause" => {
            app.cfg.paused = !app.cfg.paused;
            app.save_and_reload();
            return true;
        }
        "run_now" => {
            let target = app.ui.selected_rule.clone();
            if let Some(w) = &app.watcher {
                w.send(WatcherCmd::RunNow(target));
            }
            return false;
        }
        "dry_run" => {
            let target = app.ui.selected_rule.clone();
            app.ui.dry_run_label = target
                .as_deref()
                .and_then(|rid| app.cfg.rules.iter().find(|r| r.id == rid))
                .map(|r| r.name.clone())
                .unwrap_or_else(|| "All Rules".into());
            if let Some(w) = &app.watcher {
                w.send(WatcherCmd::DryRun(target));
            }
            return false;
        }
        "clear_dry_run" => {
            app.clear_dry_run();
            return false;
        }
        "clear_log" => {
            if let Some(w) = &app.watcher {
                w.send(WatcherCmd::ClearHistory);
            }
            return false;
        }
        "dismiss_notice" => {
            app.clear_notice();
            return false;
        }
        "tab:rules" => {
            if app.ui.editing.is_some() {
                app.request_leave_editor(LeaveTarget::RulesList);
            } else {
                app.ui.tab = ViewTab::Rules;
            }
            return false;
        }
        "tab:activity" => {
            if app.ui.editing.is_some() {
                app.request_leave_editor(LeaveTarget::Tab(ViewTab::Activity));
            } else {
                app.ui.tab = ViewTab::Activity;
            }
            return false;
        }
        "tab:settings" => {
            if app.ui.editing.is_some() {
                app.request_leave_editor(LeaveTarget::Tab(ViewTab::Settings));
            } else {
                app.ui.tab = ViewTab::Settings;
            }
            return false;
        }
        "rule_back" => {
            app.request_leave_editor(LeaveTarget::RulesList);
            return false;
        }
        "rule_save" => {
            return app.commit_editing_draft();
        }
        "rule_save_and_leave" => {
            let target = app
                .ui
                .editing
                .as_ref()
                .and_then(|e| e.pending_leave)
                .unwrap_or(LeaveTarget::RulesList);
            if app.commit_editing_draft() {
                app.apply_leave_target(target);
                return true;
            }
            return false;
        }
        "rule_discard_and_leave" => {
            let target = app
                .ui
                .editing
                .as_ref()
                .and_then(|e| e.pending_leave)
                .unwrap_or(LeaveTarget::RulesList);
            app.apply_leave_target(target);
            return false;
        }
        "rule_keep_editing" => {
            if let Some(ed) = app.ui.editing.as_mut() {
                ed.pending_leave = None;
            }
            return false;
        }
        "rule_edit_selected" => {
            if let Some(rid) = app.ui.selected_rule.as_deref()
                && let Some(rule) = app.cfg.rules.iter().find(|r| r.id == rid).cloned()
            {
                app.ui.editing = Some(EditingRule {
                    original: Some(rule.clone()),
                    draft: rule,
                    pending_leave: None,
                });
            }
            return false;
        }
        "export_rules" => {
            match export_bundle_json(&app.cfg) {
                Ok(json) => {
                    let filename =
                        format!("hexaflow-rules-{}.json", Local::now().format("%Y-%m-%d"));
                    let dest = if app.roots.downloads.is_dir() {
                        app.roots.downloads.join(&filename)
                    } else {
                        app.data_dir.join(&filename)
                    };
                    match write_atomic(&dest, json.as_bytes()) {
                        Ok(()) => {
                            app.set_notice(NoticeBanner {
                                tone: Tone::Ok,
                                title: "Rules exported to JSON".into(),
                                detail: format!("Saved to {}", dest.display()),
                            });
                        }
                        Err(err) => {
                            app.set_notice(NoticeBanner {
                                tone: Tone::Error,
                                title: "Export failed".into(),
                                detail: format!("{err}"),
                            });
                        }
                    }
                }
                Err(err) => {
                    app.set_notice(NoticeBanner {
                        tone: Tone::Error,
                        title: "Export failed".into(),
                        detail: format!("{err}"),
                    });
                }
            }
            return false;
        }
        "rule_new" => {
            let folder_id = app
                .ui
                .selected_folder
                .as_deref()
                .filter(|k| *k != ALL_FOLDERS_KEY)
                .map(str::to_owned)
                .or_else(|| app.cfg.watched_folders.first().map(|f| f.id.clone()));
            let new_rule = Rule {
                id: next_id("rule"),
                name: format!("Rule {}", app.cfg.rules.len() + 1),
                enabled: true,
                stop_on_match: true,
                notify_on_run: false,
                folder_id,
                match_mode: MatchMode::All,
                conditions: vec![Condition::new(ConditionKind::ExtensionIn {
                    extensions: vec!["pdf".into()],
                })],
                actions: vec![RuleAction::Move {
                    destination: "{downloads}/Sorted/{name}".into(),
                    collision: CollisionPolicy::Skip,
                }],
            };
            app.ui.editing = Some(EditingRule {
                draft: new_rule,
                original: None,
                pending_leave: None,
            });
            app.ui.tab = ViewTab::Rules;
            return false;
        }
        "rule_delete" => {
            if let Some(ed) = app.ui.editing.take()
                && let Some(pos) = app.cfg.rules.iter().position(|r| r.id == ed.draft.id)
            {
                app.cfg.rules.remove(pos);
                app.ui.ensure_selection(&app.cfg);
                app.save_and_reload();
                return true;
            }
            return false;
        }
        "cond_add" => {
            if let Some(rule) = app.editing_draft_mut() {
                rule.conditions
                    .push(Condition::new(ConditionKind::ExtensionIn {
                        extensions: vec!["pdf".into()],
                    }));
            }
            return false;
        }
        "act_add" => {
            if let Some(rule) = app.editing_draft_mut() {
                rule.actions.push(RuleAction::Move {
                    destination: "{downloads}/Sorted/{name}".into(),
                    collision: CollisionPolicy::Skip,
                });
            }
            return false;
        }
        "folder_add_downloads" => {
            add_quick_folder(app, "downloads", "Downloads", "{downloads}");
            return true;
        }
        "folder_add_desktop" => {
            add_quick_folder(app, "desktop", "Desktop", "{desktop}");
            return true;
        }
        "check_folder_access" => {
            app.request_folder_access(Vec::new());
            return false;
        }
        "open_files_privacy" => {
            if let Err(err) = open_files_privacy_settings() {
                app.set_notice(NoticeBanner {
                    tone: Tone::Error,
                    title: "Could not open Privacy Settings".into(),
                    detail: format!("{err}"),
                });
            }
            return false;
        }
        _ => {}
    }

    if let Some(fid) = id.strip_prefix("folder_check_access:") {
        app.request_folder_access(vec![fid.to_owned()]);
        return false;
    }

    if let Some(fid) = id.strip_prefix("folder_toggle_watch:") {
        if let Some(folder) = app.cfg.watched_folders.iter_mut().find(|f| f.id == fid) {
            folder.enabled = !folder.enabled;
            let enabled = folder.enabled;
            if enabled {
                app.save_and_reload_and_probe(vec![fid.to_owned()]);
            } else {
                app.ui.denied_folders.remove(fid);
                app.save_and_reload();
            }
            return true;
        }
        return false;
    }

    if let Some(fid) = id.strip_prefix("folder_toggle_recursive:") {
        if let Some(folder) = app.cfg.watched_folders.iter_mut().find(|f| f.id == fid) {
            folder.recursive = !folder.recursive;
            app.save_and_reload();
        }
        return false;
    }

    if let Some(fid) = id.strip_prefix("folder_del:") {
        if let Some(pos) = app.cfg.watched_folders.iter().position(|f| f.id == fid) {
            app.cfg.watched_folders.remove(pos);
            app.ui.denied_folders.remove(fid);
            app.cfg
                .rules
                .retain(|r| r.folder_id.as_deref() != Some(fid));
            if app
                .ui
                .editing
                .as_ref()
                .is_some_and(|e| e.draft.folder_id.as_deref() == Some(fid))
            {
                app.ui.editing = None;
            }
            app.ui.ensure_selection(&app.cfg);
            app.save_and_reload();
            return true;
        }
        return false;
    }

    if let Some(rid) = id.strip_prefix("rule_toggle:") {
        if let Some(rule) = app.cfg.rules.iter_mut().find(|r| r.id == rid) {
            rule.enabled = !rule.enabled;
            app.save_and_reload();
            return true;
        }
        return false;
    }

    if let Some(rid) = id.strip_prefix("rule_del:") {
        if let Some(pos) = app.cfg.rules.iter().position(|r| r.id == rid) {
            app.cfg.rules.remove(pos);
            if app.ui.selected_rule.as_deref() == Some(rid) {
                app.ui.selected_rule = None;
            }
            if app.ui.editing.as_ref().is_some_and(|e| e.draft.id == rid) {
                app.ui.editing = None;
            }
            app.ui.ensure_selection(&app.cfg);
            app.save_and_reload();
            return true;
        }
        return false;
    }

    if let Some(rid) = id.strip_prefix("rule_up:") {
        if let Some(pos) = app.cfg.rules.iter().position(|r| r.id == rid) {
            let folder = app.cfg.rules[pos].folder_id.clone();
            if let Some(prev) = (0..pos)
                .rev()
                .find(|&i| app.cfg.rules[i].folder_id == folder)
            {
                app.cfg.rules.swap(pos, prev);
                app.save_and_reload();
            }
        }
        return false;
    }

    if let Some(rid) = id.strip_prefix("rule_down:") {
        if let Some(pos) = app.cfg.rules.iter().position(|r| r.id == rid) {
            let folder = app.cfg.rules[pos].folder_id.clone();
            if let Some(next) =
                ((pos + 1)..app.cfg.rules.len()).find(|&i| app.cfg.rules[i].folder_id == folder)
            {
                app.cfg.rules.swap(pos, next);
                app.save_and_reload();
            }
        }
        return false;
    }

    if let Some(rid) = id.strip_prefix("rule_dup:") {
        if let Some(pos) = app.cfg.rules.iter().position(|r| r.id == rid) {
            let mut copy = app.cfg.rules[pos].clone();
            copy.id = next_id("rule");
            copy.name = format!("{} (Copy)", copy.name);
            app.cfg.rules.insert(pos + 1, copy);
            app.save_and_reload();
            return true;
        }
        return false;
    }

    if let Some(entry_id) = id.strip_prefix("undo:") {
        if let Some(w) = &app.watcher {
            w.send(WatcherCmd::UndoEntry(entry_id.to_owned()));
        }
        return false;
    }

    if let Some(idx_str) = id.strip_prefix("cond_remove:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && idx < rule.conditions.len()
    {
        rule.conditions.remove(idx);
        return false;
    }

    if let Some(idx_str) = id.strip_prefix("cond_negate:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(cond) = rule.conditions.get_mut(idx)
    {
        cond.negate = !cond.negate;
        return false;
    }

    if let Some(idx_str) = id.strip_prefix("act_remove:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && idx < rule.actions.len()
    {
        rule.actions.remove(idx);
        return false;
    }

    false
}

fn add_quick_folder(app: &mut AppState, id: &str, label: &str, path: &str) {
    if let Some(existing_id) = app
        .cfg
        .watched_folders
        .iter()
        .find(|f| f.id == id || f.path == path)
        .map(|f| f.id.clone())
    {
        app.ui.selected_folder = Some(existing_id.clone());
        app.request_folder_access(vec![existing_id]);
        return;
    }
    app.cfg.watched_folders.push(WatchedFolder {
        id: id.into(),
        label: label.into(),
        path: path.into(),
        recursive: false,
        enabled: true,
    });
    app.ui.selected_folder = Some(id.into());
    app.save_and_reload_and_probe(vec![id.into()]);
}

fn open_files_privacy_settings() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};
        for pane in [
            "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_FilesAndFolders",
            "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders",
        ] {
            if let Ok(status) = Command::new("/usr/bin/open")
                .arg(pane)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                && status.success()
            {
                return Ok(());
            }
        }
        anyhow::bail!("Could not open macOS Privacy & Security settings");
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

fn resolve_imported_folder_ids(cfg: &FlowConfig, imported: &[WatchedFolder]) -> Vec<String> {
    let mut ids = Vec::new();
    for folder in imported.iter().filter(|f| f.enabled) {
        if let Some(found) = cfg
            .watched_folders
            .iter()
            .find(|f| f.id == folder.id || f.path == folder.path)
            && !ids.iter().any(|id| id == &found.id)
        {
            ids.push(found.id.clone());
        }
    }
    ids
}

fn handle_toggle(app: &mut AppState, id: &str, value: bool) -> SyncFlags {
    let mut flags = SyncFlags::default();
    if id.starts_with("rule_enabled:") {
        if let Some(rule) = app.editing_draft_mut() {
            rule.enabled = value;
        }
        return flags;
    }
    if id.starts_with("rule_stop_on_match:") {
        if let Some(rule) = app.editing_draft_mut() {
            rule.stop_on_match = value;
        }
        return flags;
    }
    if id.starts_with("rule_notify:") {
        if let Some(rule) = app.editing_draft_mut() {
            rule.notify_on_run = value;
        }
        return flags;
    }
    match id {
        "cfg_ignore_hidden" => {
            app.cfg.ignore_hidden = value;
            app.save_and_reload();
            return flags;
        }
        "cfg_mcp_enabled" => {
            app.cfg.mcp_enabled = value;
            app.save_and_reload();
            return flags;
        }
        "ha_expose_plugin_switch" => {
            app.cfg.ha_expose_plugin_switch = value;
            app.save_and_reload();
            flags.ha_register = true;
            return flags;
        }
        "ha_expose_switch" => {
            app.cfg.ha_expose_switch = value;
            app.save_and_reload();
            flags.ha_register = true;
            return flags;
        }
        "ha_expose_status" => {
            app.cfg.ha_expose_status = value;
            app.save_and_reload();
            flags.ha_register = true;
            return flags;
        }
        "ha_expose_last_match" => {
            app.cfg.ha_expose_last_match = value;
            app.save_and_reload();
            flags.ha_register = true;
            return flags;
        }
        _ => {}
    }

    if let Some(idx_str) = id.strip_prefix("cond_case:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::NameMatches { case_sensitive, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *case_sensitive = value;
    } else if let Some(idx_str) = id.strip_prefix("cond_media_brackets:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::MediaParse { strip_brackets, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *strip_brackets = value;
    } else if let Some(idx_str) = id.strip_prefix("cond_shot_meta:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::IsScreenshot {
                use_os_metadata, ..
            },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *use_os_metadata = value;
    } else if let Some(idx_str) = id.strip_prefix("act_del_after:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(action) = rule.actions.get_mut(idx)
    {
        match action {
            RuleAction::ExtractArchive { delete_archive, .. } => *delete_archive = value,
            RuleAction::InstallMacDmg { delete_dmg } => *delete_dmg = value,
            _ => {}
        }
    }
    flags
}

fn handle_select(app: &mut AppState, id: &str, value: String) {
    match id {
        "folder_select" => {
            app.ui.selected_folder = Some(value);
            app.ui.selected_rule = None;
            return;
        }
        "rule_select" => {
            // Clicking the currently selected rule deselects it (returning to "Run All Rules").
            if app.ui.selected_rule.as_deref() == Some(value.as_str()) {
                app.ui.selected_rule = None;
            } else {
                app.ui.selected_rule = Some(value);
            }
            return;
        }
        "rule_match_mode" => {
            if let Some(rule) = app.editing_draft_mut() {
                rule.match_mode = if value == "any" {
                    MatchMode::Any
                } else {
                    MatchMode::All
                };
            }
            return;
        }
        _ => {}
    }

    if let Some(idx_str) = id.strip_prefix("cond_type:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(cond) = rule.conditions.get_mut(idx)
    {
        cond.kind = ConditionKind::default_for_type(&value);
        return;
    }
    if let Some(idx_str) = id.strip_prefix("cond_name_op:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::NameMatches { op, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *op = NameMatchOp::from_id(&value);
        return;
    }
    if let Some(idx_str) = id.strip_prefix("cond_media_kind:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::MediaParse { kind, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *kind = MediaKind::from_id(&value);
        return;
    }
    if let Some(idx_str) = id.strip_prefix("cond_pdf_op:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::PdfPages { op, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *op = PdfPageOp::from_id(&value);
        return;
    }
    if let Some(idx_str) = id.strip_prefix("cond_size_op:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::FileSize { op, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *op = SizeAgeOp::from_id(&value);
        return;
    }
    if let Some(idx_str) = id.strip_prefix("cond_age_op:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::FileAge { op, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *op = SizeAgeOp::from_id(&value);
        return;
    }
    if let Some(idx_str) = id.strip_prefix("cond_os:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::PlatformIs { os },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *os = PlatformOs::from_id(&value);
        return;
    }
    if let Some(idx_str) = id.strip_prefix("act_type:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(action) = rule.actions.get_mut(idx)
    {
        *action = RuleAction::default_for_type(&value);
        return;
    }
    if let Some(idx_str) = id.strip_prefix("act_collision:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(action) = rule.actions.get_mut(idx)
    {
        let policy = CollisionPolicy::from_id(&value);
        match action {
            RuleAction::Move { collision, .. }
            | RuleAction::Copy { collision, .. }
            | RuleAction::Rename { collision, .. } => *collision = policy,
            _ => {}
        }
    }
}

fn parse_trailing_idx(id: &str, prefix: &str) -> Option<usize> {
    let rest = id.strip_prefix(prefix)?;
    rest.rsplit(':').next()?.parse::<usize>().ok()
}

fn handle_input(app: &mut AppState, id: &str, value: String) {
    if id.starts_with("rule_name:") {
        if let Some(rule) = app.editing_draft_mut() {
            rule.name = value.trim().to_owned();
        }
        return;
    }

    match id {
        "cfg_debounce_ms" => {
            if let Ok(ms) = value.trim().parse::<u64>() {
                app.cfg.debounce_ms = ms;
                app.save_and_reload();
            }
            return;
        }
        "cfg_stability_checks" => {
            if let Ok(n) = value.trim().parse::<u32>() {
                app.cfg.stability_checks = n;
                app.save_and_reload();
            }
            return;
        }
        "cfg_history_limit" => {
            if let Ok(n) = value.trim().parse::<usize>() {
                app.cfg.history_limit = n;
                app.save_and_reload();
                app.history.truncate(app.cfg.history_limit);
            }
            return;
        }
        "cfg_ignore_exts" => {
            app.cfg.ignore_extensions = parse_extensions_csv(&value);
            app.save_and_reload();
            return;
        }
        _ => {}
    }

    if let Some(idx) = parse_trailing_idx(id, "cond_ext:")
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::ExtensionIn { extensions },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *extensions = parse_extensions_csv(&value);
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "cond_name_val:")
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::NameMatches { value: pat, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *pat = value;
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "cond_media_junk:")
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::MediaParse { junk_words, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *junk_words = value;
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "cond_shot_pat:")
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::IsScreenshot { pattern, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *pattern = value;
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "cond_pdf_pages:")
        && let Ok(n) = value.trim().parse::<u32>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::PdfPages { pages, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *pages = n;
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "cond_size_mb:")
        && let Ok(n) = value.trim().parse::<u64>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::FileSize { mb, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *mb = n;
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "cond_age_hours:")
        && let Ok(n) = value.trim().parse::<u64>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(Condition {
            kind: ConditionKind::FileAge { hours, .. },
            ..
        }) = rule.conditions.get_mut(idx)
    {
        *hours = n;
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "act_dest:")
        && let Some(rule) = app.editing_draft_mut()
        && let Some(action) = rule.actions.get_mut(idx)
    {
        match action {
            RuleAction::Move { destination, .. }
            | RuleAction::Copy { destination, .. }
            | RuleAction::ExtractArchive { destination, .. } => *destination = value,
            _ => {}
        }
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "act_pattern:")
        && let Some(rule) = app.editing_draft_mut()
        && let Some(RuleAction::Rename { pattern, .. }) = rule.actions.get_mut(idx)
    {
        *pattern = value;
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "act_script_prog:")
        && let Some(rule) = app.editing_draft_mut()
        && let Some(RuleAction::RunScript { program, .. }) = rule.actions.get_mut(idx)
    {
        *program = value.trim().to_owned();
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "act_script_args:")
        && let Some(rule) = app.editing_draft_mut()
        && let Some(RuleAction::RunScript { args, .. }) = rule.actions.get_mut(idx)
    {
        *args = parse_args_line(&value);
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "act_script_cwd:")
        && let Some(rule) = app.editing_draft_mut()
        && let Some(RuleAction::RunScript { working_dir, .. }) = rule.actions.get_mut(idx)
    {
        let trimmed = value.trim();
        *working_dir = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "act_script_timeout:")
        && let Ok(secs) = value.trim().parse::<u32>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(RuleAction::RunScript { timeout_secs, .. }) = rule.actions.get_mut(idx)
    {
        *timeout_secs = secs;
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "act_notify_title:")
        && let Some(rule) = app.editing_draft_mut()
        && let Some(RuleAction::Notify { title, .. }) = rule.actions.get_mut(idx)
    {
        *title = value;
        return;
    }
    if let Some(idx) = parse_trailing_idx(id, "act_notify_msg:")
        && let Some(rule) = app.editing_draft_mut()
        && let Some(RuleAction::Notify { message, .. }) = rule.actions.get_mut(idx)
    {
        *message = value;
    }
}

fn handle_picked_paths(app: &mut AppState, id: &str, paths: Vec<String>) -> bool {
    let Some(first) = paths.into_iter().next() else {
        return false;
    };
    match id {
        "folder_pick_new" => {
            let picked = Path::new(&first);
            if let Some(existing_id) = app
                .cfg
                .watched_folders
                .iter()
                .find(|f| f.path == first || expand_dir_template(&f.path, &app.roots) == picked)
                .map(|f| f.id.clone())
            {
                app.ui.selected_folder = Some(existing_id.clone());
                app.ui.selected_rule = None;
                app.ui.tab = ViewTab::Rules;
                app.request_folder_access(vec![existing_id]);
                return false;
            }
            let label = picked
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Folder")
                .to_owned();
            let fid = next_id("folder");
            app.cfg.watched_folders.push(WatchedFolder {
                id: fid.clone(),
                label,
                path: first,
                recursive: false,
                enabled: true,
            });
            app.ui.selected_folder = Some(fid.clone());
            app.ui.selected_rule = None;
            app.ui.tab = ViewTab::Rules;
            app.save_and_reload_and_probe(vec![fid]);
            return true;
        }
        "import_rules" => {
            match fs::read_to_string(&first)
                .and_then(|raw| import_bundle_str(&raw).map_err(io::Error::other))
            {
                Ok(imported) => {
                    let disabled = imported.disabled_unsafe_rules;
                    let imported_folders = imported.bundle.watched_folders.clone();
                    let (f_added, r_added) = merge_bundle(&mut app.cfg, imported.bundle);
                    let probe_ids = resolve_imported_folder_ids(&app.cfg, &imported_folders);
                    app.ui.editing = None;
                    app.ui.selected_rule = None;
                    app.ui.tab = ViewTab::Rules;
                    app.ui.ensure_selection(&app.cfg);
                    if disabled > 0 {
                        app.set_notice(NoticeBanner {
                            tone: Tone::Warn,
                            title: format!(
                                "Imported {r_added} rule(s), {f_added} folder(s) — {disabled} disabled for review"
                            ),
                            detail: "Rules with RunScript or Delete are imported disabled. Review them before enabling.".into(),
                        });
                    } else {
                        app.set_notice(NoticeBanner {
                            tone: Tone::Ok,
                            title: format!("Imported {r_added} rule(s), {f_added} folder(s)"),
                            detail: String::new(),
                        });
                    }
                    app.save_and_reload_and_probe(probe_ids);
                    return true;
                }
                Err(err) => {
                    app.set_notice(NoticeBanner {
                        tone: Tone::Error,
                        title: "Import failed".into(),
                        detail: format!("{err}"),
                    });
                    return false;
                }
            }
        }
        _ => {}
    }

    if let Some(idx_str) = id.strip_prefix("act_dest_pick:")
        && let Ok(idx) = idx_str.parse::<usize>()
        && let Some(rule) = app.editing_draft_mut()
        && let Some(action) = rule.actions.get_mut(idx)
    {
        let template_dest = format!("{}/{{name}}", first.trim_end_matches(['/', '\\']));
        match action {
            RuleAction::Move { destination, .. } | RuleAction::Copy { destination, .. } => {
                *destination = template_dest;
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn global_pause_toggle_syncs_tray_glyphs_and_ha_state() {
        let dir = tempdir().unwrap();
        let mut cfg = FlowConfig::default();
        let imported =
            import_bundle_str(include_str!("../examples/autoflow-classic.json")).unwrap();
        merge_bundle(&mut cfg, imported.bundle);
        let mut app = AppState::new(dir.path().to_path_buf(), cfg, Vec::new());

        let running = build_tray_item(&app.cfg);
        assert_eq!(running.label, "HexaFlow");
        assert_eq!(running.right_label.as_deref(), Some("\u{23F8}\u{FE0E}"));
        assert_eq!(ha_switch_state(&app.cfg), "on");

        assert!(
            handle_host_message(
                &mut app,
                HostMessage::Action {
                    id: "tray_toggle_pause".into()
                }
            )
            .global
        );
        assert!(app.cfg.paused);
        let paused = build_tray_item(&app.cfg);
        assert_eq!(paused.label, "HexaFlow");
        assert_eq!(paused.right_label.as_deref(), Some("\u{25B6}\u{FE0E}"));
        assert_eq!(ha_switch_state(&app.cfg), "off");

        assert!(
            handle_host_message(
                &mut app,
                HostMessage::HaCommand {
                    id: "rules_active".into(),
                    payload: "ON".into()
                }
            )
            .global
        );
        assert!(!app.cfg.paused);
        let resumed = build_tray_item(&app.cfg);
        assert_eq!(resumed.label, "HexaFlow");
        assert_eq!(resumed.right_label.as_deref(), Some("\u{23F8}\u{FE0E}"));
        assert_eq!(ha_switch_state(&app.cfg), "on");

        for r in &mut app.cfg.rules {
            r.enabled = false;
        }
        let idle = build_tray_item(&app.cfg);
        assert_eq!(idle.label, "HexaFlow");
        assert!(idle.right_label.is_none());
        assert!(!idle.enabled);
        assert!(idle.action_id.is_none());
    }

    #[test]
    fn notice_and_dry_run_auto_clear_after_ttl() {
        let dir = tempdir().unwrap();
        let mut app = AppState::new(dir.path().to_path_buf(), FlowConfig::default(), Vec::new());
        app.set_notice(NoticeBanner {
            tone: Tone::Ok,
            title: "Imported 3 rule(s)".into(),
            detail: String::new(),
        });
        app.set_dry_run_results(Vec::new(), 0);
        assert!(app.ui.notice.is_some());
        assert!(app.ui.dry_run_ran);

        let now = Instant::now();
        assert!(!app.expire_timers(now));
        assert!(app.expire_timers(now + NOTICE_TTL + Duration::from_secs(1)));
        assert!(app.ui.notice.is_none());
        assert!(app.ui.dry_run_ran);

        assert!(app.expire_timers(now + DRY_RUN_TTL + Duration::from_secs(1)));
        assert!(!app.ui.dry_run_ran);
        assert!(app.next_expiry().is_none());
    }

    #[test]
    fn ha_entity_toggles_filter_registered_entities() {
        let dir = tempdir().unwrap();
        let mut app = AppState::new(dir.path().to_path_buf(), FlowConfig::default(), Vec::new());
        assert_eq!(build_ha_entities(&app.cfg, "Idle").len(), 3);

        let flags = handle_host_message(
            &mut app,
            HostMessage::Toggle {
                id: "ha_expose_status".into(),
                value: false,
            },
        );
        assert!(flags.ha_register);
        let ids: Vec<String> = build_ha_entities(&app.cfg, "Idle")
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ids, vec!["rules_active", "last_match"]);

        assert!(app.cfg.ha_expose_plugin_switch);
        let flags = handle_host_message(
            &mut app,
            HostMessage::Toggle {
                id: "ha_expose_plugin_switch".into(),
                value: false,
            },
        );
        assert!(flags.ha_register);
        assert!(!app.cfg.ha_expose_plugin_switch);
    }

    #[test]
    fn rule_selection_toggles_and_opens_editor_hiding_host_header() {
        let dir = tempdir().unwrap();
        let mut cfg = FlowConfig::default();
        let imported =
            import_bundle_str(include_str!("../examples/autoflow-classic.json")).unwrap();
        merge_bundle(&mut cfg, imported.bundle);
        let mut app = AppState::new(dir.path().to_path_buf(), cfg, Vec::new());

        let rid = app.cfg.rules[1].id.clone(); // downloads rule
        handle_host_message(
            &mut app,
            HostMessage::Select {
                id: "rule_select".into(),
                value: rid.clone(),
            },
        );
        assert_eq!(app.ui.selected_rule.as_deref(), Some(rid.as_str()));

        // Open selected rule via Edit Rule button
        handle_host_message(
            &mut app,
            HostMessage::Action {
                id: "rule_edit_selected".into(),
            },
        );
        let doc = build_ui(&app.cfg, &app.history, &app.ui);
        assert!(doc.hide_host_header);
        assert_eq!(doc.sticky_top.len(), 1); // Only Back/Save/Delete row

        // Toggle notify_on_run and save
        handle_host_message(
            &mut app,
            HostMessage::Toggle {
                id: format!("rule_notify:{rid}"),
                value: true,
            },
        );
        assert!(
            handle_host_message(
                &mut app,
                HostMessage::Action {
                    id: "rule_save_and_leave".into(),
                }
            )
            .global
        );
        assert!(
            app.cfg
                .rules
                .iter()
                .find(|r| r.id == rid)
                .unwrap()
                .notify_on_run
        );

        // Clicking selected rule again deselects it
        handle_host_message(
            &mut app,
            HostMessage::Select {
                id: "rule_select".into(),
                value: rid,
            },
        );
        assert!(app.ui.selected_rule.is_none());
    }

    #[test]
    fn folder_context_menu_toggles_and_cascade_deletes_rules() {
        let dir = tempdir().unwrap();
        let mut cfg = FlowConfig::default();
        let imported =
            import_bundle_str(include_str!("../examples/autoflow-classic.json")).unwrap();
        merge_bundle(&mut cfg, imported.bundle);
        let mut app = AppState::new(dir.path().to_path_buf(), cfg, Vec::new());

        assert!(
            handle_host_message(
                &mut app,
                HostMessage::Action {
                    id: "folder_toggle_watch:downloads".into()
                }
            )
            .global
        );
        assert!(!app.cfg.watched_folders[0].enabled);
        handle_host_message(
            &mut app,
            HostMessage::Action {
                id: "folder_toggle_recursive:downloads".into(),
            },
        );
        assert!(app.cfg.watched_folders[0].recursive);

        assert!(
            handle_host_message(
                &mut app,
                HostMessage::Action {
                    id: "folder_del:downloads".into()
                }
            )
            .global
        );
        assert_eq!(app.cfg.watched_folders.len(), 1);
        assert_eq!(app.cfg.watched_folders[0].id, "desktop");
        assert_eq!(app.cfg.rules.len(), 1);
        assert_eq!(app.cfg.rules[0].folder_id.as_deref(), Some("desktop"));
    }

    #[test]
    fn edit_rule_warns_on_unsaved_changes_with_save_or_discard() {
        let dir = tempdir().unwrap();
        let mut cfg = FlowConfig::default();
        let imported =
            import_bundle_str(include_str!("../examples/autoflow-classic.json")).unwrap();
        merge_bundle(&mut cfg, imported.bundle);
        let mut app = AppState::new(dir.path().to_path_buf(), cfg, Vec::new());

        let rid = app.cfg.rules[1].id.clone();
        let orig_name = app.cfg.rules[1].name.clone();

        handle_host_message(
            &mut app,
            HostMessage::Select {
                id: "rule_select".into(),
                value: rid.clone(),
            },
        );
        handle_host_message(
            &mut app,
            HostMessage::Action {
                id: "rule_edit_selected".into(),
            },
        );
        handle_host_message(
            &mut app,
            HostMessage::Input {
                id: format!("rule_name:{rid}"),
                value: "Renamed Draft".into(),
            },
        );
        handle_host_message(
            &mut app,
            HostMessage::Action {
                id: "rule_back".into(),
            },
        );
        assert_eq!(
            app.ui.editing.as_ref().and_then(|e| e.pending_leave),
            Some(LeaveTarget::RulesList)
        );
        assert_eq!(app.cfg.rules[1].name, orig_name);

        handle_host_message(
            &mut app,
            HostMessage::Action {
                id: "rule_discard_and_leave".into(),
            },
        );
        assert!(app.ui.editing.is_none());
        assert_eq!(app.cfg.rules[1].name, orig_name);
    }
}
