//! Hexa-MicPrivacy — Door-sensor microphone privacy lock, focus-on-open, and global mic mute.
#![allow(dead_code)]

mod atomic_file;
mod audio;
mod config;
mod door;
mod focus_target;
mod ha;
mod privacy;
mod protocol;
mod ui;
#[cfg(windows)]
mod windows_com;

use crate::{
    audio::WatchEvent,
    config::{MAX_DOOR_RELEASE_DELAY_SECS, PluginConfig},
    door::{Door, DoorTransition},
    focus_target::{DoorFocus, Target as FocusTarget},
    ha::{DoorState, HaCredentials, HaEntity, HaStatus},
    privacy::{MicState, Privacy},
    protocol::{
        HaEntityKind, HaEntitySpec, HostMessage, MAX_LINE_BYTES, PROTOCOL_VERSION, PluginMessage,
        Tone, read_bounded_line, write_message,
    },
    ui::{UiSnapshot, ViewTab, build_tray, build_ui, status_summary, tray_icon_state},
};
use anyhow::Result;
use std::{
    io::{self, BufReader, BufWriter},
    path::PathBuf,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

const SAFETY_POLL: Duration = Duration::from_secs(60);
const HOTKEY_TOGGLE_MIC: &str = "toggle_mic";

/// On macOS, `xzone_malloc` retains freed >=16 KB buffers in `Malloc Small` slabs and ignores
/// `malloc_zone_pressure_relief`. Routing page-sized+ allocations directly through `mmap`/`munmap`
/// returns burst buffers (TLS/WS frames, HA sensor JSON, UI snapshots) to the kernel immediately.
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum MicTrigger {
    Shortcut,
    HomeAssistant,
}

enum Event {
    Host(HostMessage),
    HostEof,
    Audio(WatchEvent),
    Door(u64, DoorState, HaStatus),
    DoorAuthorized(u64, u64, DoorState),
    SensorsLoaded(Result<Vec<HaEntity>, String>),
    TargetsLoaded(Result<Vec<FocusTarget>, String>),
}

fn send_msg(out: &mut BufWriter<io::StdoutLock<'_>>, msg: &PluginMessage) {
    if let Err(err) = write_message(out, msg) {
        eprintln!("stdout write failed: {err:#}");
    }
}

fn toggle_target(mic: MicState, locked: bool) -> Option<bool> {
    if locked {
        return Some(true);
    }
    match mic {
        MicState::Enabled | MicState::Mixed | MicState::Error => Some(false),
        MicState::Muted => Some(true),
        MicState::Unknown => None,
    }
}

fn send_ha_register(
    out: &mut BufWriter<io::StdoutLock<'_>>,
    config: &PluginConfig,
    mic_state: MicState,
    status_text: &str,
) {
    let mut entities = Vec::new();
    if config.expose_mic_switch {
        entities.push(HaEntitySpec {
            id: "microphone".into(),
            kind: HaEntityKind::Switch,
            name: "Microphone".into(),
            icon: Some("mdi:microphone".into()),
            state: mic_state
                .ha_enabled()
                .map(|on| if on { "on" } else { "off" }.into()),
        });
    }
    if config.expose_door_switch {
        entities.push(HaEntitySpec {
            id: "door_protection".into(),
            kind: HaEntityKind::Switch,
            name: "Door Privacy".into(),
            icon: Some("mdi:door-closed-lock".into()),
            state: Some(if config.door_protection { "on" } else { "off" }.into()),
        });
    }
    if config.expose_status_sensor {
        entities.push(HaEntitySpec {
            id: "status".into(),
            kind: HaEntityKind::Sensor,
            name: "Door Privacy Status".into(),
            icon: Some("mdi:shield-lock".into()),
            state: Some(status_text.to_owned()),
        });
    }
    send_msg(
        out,
        &PluginMessage::HaRegister {
            entities,
            plugin_switch: config.expose_plugin_switch,
        },
    );
}

fn main() -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    // Wait for Init message on stdin first.
    let mut reader = BufReader::new(stdin.lock());
    let data_dir = loop {
        match read_bounded_line(&mut reader, MAX_LINE_BYTES)? {
            None => return Ok(()),
            Some(line) if line.trim().is_empty() => continue,
            Some(line) => match serde_json::from_str::<HostMessage>(&line) {
                Ok(HostMessage::Init { data_dir, .. }) => break PathBuf::from(data_dir),
                Ok(HostMessage::Shutdown) => return Ok(()),
                _ => continue,
            },
        }
    };
    std::fs::create_dir_all(&data_dir)?;

    let mut config = PluginConfig::load(&data_dir).unwrap_or_default();
    let mut privacy = Privacy::load(&data_dir.join("state.json"))?;
    let mut door = Door::new();
    let mut creds = HaCredentials::default();
    let mut door_sensors: Vec<HaEntity> = Vec::new();
    let mut sensor_filter = String::new();
    // Lazy-loaded on "refresh_targets" so startup never touches AppKit/NSWorkspace/AX.
    let mut focus_targets: Vec<FocusTarget> = Vec::new();
    let mut switch_focus = focus_target::worker();
    let mut tab = ViewTab::Privacy;
    let mut door_setup_expanded = config.door_protection;

    let mut mic_state = MicState::Unknown;
    let mut suspended = false;
    let mut notice: Option<(Tone, String, Instant)> = None;
    let mut hotkey_error: Option<String> = None;
    let mut pending_override_trigger: Option<MicTrigger> = None;

    let (tx, rx) = mpsc::channel::<Event>();

    // Spawn stdin reader thread.
    drop(reader);
    {
        let tx = tx.clone();
        let _ = thread::Builder::new()
            .name("mic-privacy-in".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let stdin = io::stdin();
                let mut reader = BufReader::new(stdin.lock());
                loop {
                    match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
                        Ok(None) => {
                            let _ = tx.send(Event::HostEof);
                            break;
                        }
                        Ok(Some(line)) if line.trim().is_empty() => continue,
                        Ok(Some(line)) => {
                            if let Ok(msg) = serde_json::from_str::<HostMessage>(&line) {
                                let is_shutdown = matches!(msg, HostMessage::Shutdown);
                                let _ = tx.send(Event::Host(msg));
                                if is_shutdown {
                                    break;
                                }
                            }
                        }
                        Err(err) => {
                            eprintln!("stdin read error: {err:#}");
                            let _ = tx.send(Event::HostEof);
                            break;
                        }
                    }
                }
            });
    }

    // Start OS audio engine & watcher.
    let audio_engine = audio::Audio::new()?;
    let mut audio_watch = {
        let tx = tx.clone();
        audio_engine
            .watch(Arc::new(move |ev| {
                let _ = tx.send(Event::Audio(ev));
            }))
            .ok()
    };

    let mut last_ha_mic: Option<String> = None;
    let mut last_ha_door_prot: Option<String> = None;
    let mut last_ha_status: Option<String> = None;

    let reconcile = |audio_engine: &audio::Audio,
                     privacy: &mut Privacy,
                     door: &Door,
                     config: &PluginConfig,
                     suspended: bool,
                     command: Option<bool>,
                     mic_state: &mut MicState| {
        let protection = door.apply_privacy(privacy, config.door_protection, suspended);
        let allow_restore = protection.allows_restore();
        match audio_engine.inputs() {
            Ok(inputs) => match privacy.tick_microphone(&inputs, command, allow_restore) {
                Ok(reading) => *mic_state = reading.state,
                Err(err) => {
                    eprintln!("Microphone control failed: {err:#}");
                    *mic_state = MicState::Error;
                }
            },
            Err(err) => {
                eprintln!("Audio input enumeration failed: {err:#}");
                *mic_state = MicState::Error;
            }
        }
    };

    reconcile(
        &audio_engine,
        &mut privacy,
        &door,
        &config,
        suspended,
        None,
        &mut mic_state,
    );

    // Emit Ready, HA entity registration, hotkey registration, and initial UI/Tray.
    send_msg(
        &mut out,
        &PluginMessage::Ready {
            protocol: PROTOCOL_VERSION,
            status: "Ready".into(),
        },
    );
    send_ha_register(&mut out, &config, mic_state, "Ready");
    if !config.hotkey.trim().is_empty() {
        send_msg(
            &mut out,
            &PluginMessage::RegisterHotkey {
                id: HOTKEY_TOGGLE_MIC.into(),
                chord: config.hotkey.clone(),
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    let publish_all = |out: &mut BufWriter<io::StdoutLock<'_>>,
                       tab: ViewTab,
                       door_setup_expanded: bool,
                       config: &PluginConfig,
                       creds: &HaCredentials,
                       mic: MicState,
                       locked: bool,
                       door_state: DoorState,
                       ha_status: HaStatus,
                       door_sensors: &[HaEntity],
                       sensor_filter: &str,
                       focus_targets: &[FocusTarget],
                       notice: &Option<(Tone, String, Instant)>,
                       hotkey_error: &Option<String>,
                       last_ha_mic: &mut Option<String>,
                       last_ha_door_prot: &mut Option<String>,
                       last_ha_status: &mut Option<String>| {
        let active_notice = notice
            .as_ref()
            .filter(|(_, _, exp)| *exp > Instant::now())
            .map(|(t, m, _)| (*t, m.as_str()));
        let snap = UiSnapshot {
            tab,
            door_setup_expanded,
            config,
            creds,
            mic,
            locked,
            door_state,
            ha_status,
            door_sensors,
            sensor_filter,
            focus_targets,
            notice: active_notice,
            hotkey_error: hotkey_error.as_deref(),
        };
        let (badge, tone, detail) = status_summary(&snap);
        send_msg(
            out,
            &PluginMessage::Status {
                badge: badge.clone(),
                tone,
                detail: detail.clone(),
            },
        );
        send_msg(
            out,
            &PluginMessage::Tray {
                item: build_tray(&snap),
                icon_state: tray_icon_state(&snap),
            },
        );
        send_msg(
            out,
            &PluginMessage::Ui {
                doc: build_ui(&snap),
            },
        );

        if config.expose_mic_switch
            && let Some(enabled) = mic.ha_enabled()
        {
            let val = if enabled { "on" } else { "off" }.to_owned();
            if last_ha_mic.as_ref() != Some(&val) {
                *last_ha_mic = Some(val.clone());
                send_msg(
                    out,
                    &PluginMessage::HaState {
                        id: "microphone".into(),
                        state: val,
                    },
                );
            }
        }
        if config.expose_door_switch {
            let prot_val = if config.door_protection { "on" } else { "off" }.to_owned();
            if last_ha_door_prot.as_ref() != Some(&prot_val) {
                *last_ha_door_prot = Some(prot_val.clone());
                send_msg(
                    out,
                    &PluginMessage::HaState {
                        id: "door_protection".into(),
                        state: prot_val,
                    },
                );
            }
        }
        if config.expose_status_sensor {
            let status_val = format!("{badge}: {detail}");
            if last_ha_status.as_ref() != Some(&status_val) {
                *last_ha_status = Some(status_val.clone());
                send_msg(
                    out,
                    &PluginMessage::HaState {
                        id: "status".into(),
                        state: status_val,
                    },
                );
            }
        }
    };

    publish_all(
        &mut out,
        tab,
        door_setup_expanded,
        &config,
        &creds,
        mic_state,
        privacy.locked(),
        door.state,
        door.ha,
        &door_sensors,
        &sensor_filter,
        &focus_targets,
        &notice,
        &hotkey_error,
        &mut last_ha_mic,
        &mut last_ha_door_prot,
        &mut last_ha_status,
    );

    let spawn_sensor_fetch = |creds: &HaCredentials, tx: &mpsc::Sender<Event>| {
        if !creds.configured() {
            return;
        }
        let creds = creds.clone();
        let tx = tx.clone();
        thread::spawn(move || {
            let res = ha::list_binary_sensors(&creds).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Event::SensorsLoaded(res));
        });
    };

    let restart_door = |door: &mut Door,
                        creds: &HaCredentials,
                        config: &PluginConfig,
                        suspended: bool,
                        tx: &mpsc::Sender<Event>| {
        let tx = tx.clone();
        door.restart(
            creds,
            config.door_entity.as_deref(),
            config.door_protection,
            suspended,
            move |gen_id, state, status| {
                let _ = tx.send(Event::Door(gen_id, state, status));
            },
        );
    };

    loop {
        let now = Instant::now();
        let next_deadline = [
            door.release_at,
            notice.as_ref().map(|(_, _, exp)| *exp),
            Some(now + SAFETY_POLL),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(now + SAFETY_POLL);

        let wait = next_deadline.saturating_duration_since(now);
        let event = match rx.recv_timeout(wait) {
            Ok(ev) => Some(ev),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let mut command: Option<bool> = None;
        let mut command_trigger: Option<MicTrigger> = None;
        let mut need_publish = false;
        let mut need_ha_register = false;
        let mut focus_restore_now = false;
        let mut notify_door_released = false;

        if let Some((_, _, exp)) = notice
            && Instant::now() >= exp
        {
            notice = None;
            need_publish = true;
        }

        #[allow(clippy::too_many_arguments)]
        let mut handle_mic_command =
            |want_enable: bool,
             trigger: Option<MicTrigger>,
             door: &mut Door,
             privacy: &Privacy,
             creds: &HaCredentials,
             config: &PluginConfig,
             suspended: bool,
             command: &mut Option<bool>,
             command_trigger: &mut Option<MicTrigger>,
             focus_restore_now: &mut bool| {
                if !want_enable {
                    *command = Some(false);
                    *command_trigger = trigger;
                    return;
                }
                if door.state == DoorState::Closed && door.release_at.is_some() {
                    door.cancel_release_delay();
                    *focus_restore_now = true;
                    eprintln!("door: release delay cancelled by manual unmute");
                    *command = Some(true);
                    *command_trigger = trigger;
                    return;
                }
                if !config.door_protection
                    || suspended
                    || matches!(door.state, DoorState::Unknown | DoorState::Offline)
                    || door.mic_released
                    || (door.allows_restore() && !privacy.locked())
                {
                    *command = Some(true);
                    *command_trigger = trigger;
                } else if config.allow_mic_override
                    && door.state == DoorState::Open
                    && let Some(entity) = config.door_entity.as_deref()
                {
                    pending_override_trigger = trigger;
                    let tx = tx.clone();
                    door.request_enable(creds, entity, move |gen_id, req, state| {
                        let _ = tx.send(Event::DoorAuthorized(gen_id, req, state));
                    });
                }
            };

        match event {
            Some(Event::HostEof) | Some(Event::Host(HostMessage::Shutdown)) => break,
            Some(Event::Host(HostMessage::HaConfig { url, token })) => {
                let next = HaCredentials { url, token };
                if next != creds {
                    creds = next;
                    restart_door(&mut door, &creds, &config, suspended, &tx);
                    if !creds.configured() {
                        door_sensors.clear();
                    }
                    need_publish = true;
                }
            }
            Some(Event::Host(HostMessage::Action { id })) => {
                match id.as_str() {
                    "tab:privacy" => tab = ViewTab::Privacy,
                    "tab:settings" => tab = ViewTab::Settings,
                    "toggle_door_setup" => door_setup_expanded = !door_setup_expanded,
                    "dismiss_notice" => notice = None,
                    "record_hotkey" => {
                        send_msg(
                            &mut out,
                            &PluginMessage::RecordHotkey {
                                id: HOTKEY_TOGGLE_MIC.into(),
                                current: config.hotkey.clone(),
                                title: "Record microphone shortcut".into(),
                            },
                        );
                    }
                    "clear_hotkey" => {
                        config.hotkey.clear();
                        hotkey_error = None;
                        let _ = config.save(&data_dir);
                        send_msg(
                            &mut out,
                            &PluginMessage::RegisterHotkey {
                                id: HOTKEY_TOGGLE_MIC.into(),
                                chord: String::new(),
                            },
                        );
                    }
                    "toggle_mic" => {
                        if let Some(enable) = toggle_target(mic_state, privacy.locked()) {
                            handle_mic_command(
                                enable,
                                None,
                                &mut door,
                                &privacy,
                                &creds,
                                &config,
                                suspended,
                                &mut command,
                                &mut command_trigger,
                                &mut focus_restore_now,
                            );
                        }
                    }
                    "refresh_sensors" => {
                        spawn_sensor_fetch(&creds, &tx);
                        notice = Some((
                            Tone::Accent,
                            "Refreshing Home Assistant sensors...".into(),
                            Instant::now() + Duration::from_secs(4),
                        ));
                    }
                    "refresh_targets" => {
                        let tx = tx.clone();
                        thread::spawn(move || {
                            let res = focus_target::targets().map_err(|e| format!("{e:#}"));
                            let _ = tx.send(Event::TargetsLoaded(res));
                        });
                        notice = Some((
                            Tone::Accent,
                            "Refreshing windows and displays...".into(),
                            Instant::now() + Duration::from_secs(4),
                        ));
                    }
                    _ => {}
                }
                need_publish = true;
            }
            Some(Event::Host(HostMessage::Toggle { id, value })) => {
                match id.as_str() {
                    "door_protection" => {
                        config.door_protection = value;
                        if value {
                            door_setup_expanded = true;
                        }
                        let _ = config.save(&data_dir);
                        restart_door(&mut door, &creds, &config, suspended, &tx);
                        switch_focus(DoorFocus::Reset);
                    }
                    "allow_mic_override" => {
                        config.allow_mic_override = value;
                        if !value {
                            door.revoke_override();
                        }
                        let _ = config.save(&data_dir);
                    }
                    "restore_focus_on_close" => {
                        config.restore_focus_on_close = value;
                        let _ = config.save(&data_dir);
                        if !value {
                            switch_focus(DoorFocus::Reset);
                        }
                    }
                    "notifications" => {
                        config.notifications = value;
                        let _ = config.save(&data_dir);
                    }
                    "notify_shortcut" => {
                        config.notify_shortcut = value;
                        let _ = config.save(&data_dir);
                    }
                    "notify_ha" => {
                        config.notify_ha = value;
                        let _ = config.save(&data_dir);
                    }
                    "expose_mic_switch" => {
                        config.expose_mic_switch = value;
                        let _ = config.save(&data_dir);
                        last_ha_mic = None;
                        need_ha_register = true;
                    }
                    "expose_door_switch" => {
                        config.expose_door_switch = value;
                        let _ = config.save(&data_dir);
                        last_ha_door_prot = None;
                        need_ha_register = true;
                    }
                    "expose_status_sensor" => {
                        config.expose_status_sensor = value;
                        let _ = config.save(&data_dir);
                        last_ha_status = None;
                        need_ha_register = true;
                    }
                    "expose_plugin_switch" => {
                        config.expose_plugin_switch = value;
                        let _ = config.save(&data_dir);
                        need_ha_register = true;
                    }
                    "show_tray_item" => {
                        config.show_tray_item = value;
                        let _ = config.save(&data_dir);
                    }
                    "show_tray_icon_state" => {
                        config.show_tray_icon_state = value;
                        let _ = config.save(&data_dir);
                    }
                    _ => {}
                }
                need_publish = true;
            }
            Some(Event::Host(HostMessage::Select { id, value })) => {
                match id.as_str() {
                    "door_entity" => {
                        config.door_entity = if value.trim().is_empty() {
                            None
                        } else {
                            Some(value)
                        };
                        let _ = config.save(&data_dir);
                        restart_door(&mut door, &creds, &config, suspended, &tx);
                        switch_focus(DoorFocus::Reset);
                    }
                    "focus_on_open" => {
                        config.focus_on_open = if value.trim().is_empty() {
                            None
                        } else {
                            serde_json::from_str::<FocusTarget>(&value).ok()
                        };
                        let _ = config.save(&data_dir);
                        switch_focus(DoorFocus::Reset);
                    }
                    _ => {}
                }
                need_publish = true;
            }
            Some(Event::Host(HostMessage::Input { id, value })) => match id.as_str() {
                "hotkey" => {
                    let trimmed = value.trim().to_owned();
                    config.hotkey = trimmed.clone();
                    hotkey_error = None;
                    let _ = config.save(&data_dir);
                    send_msg(
                        &mut out,
                        &PluginMessage::RegisterHotkey {
                            id: HOTKEY_TOGGLE_MIC.into(),
                            chord: trimmed,
                        },
                    );
                    need_publish = true;
                }
                "sensor_filter" => {
                    sensor_filter = value;
                    need_publish = true;
                }
                "door_release_delay_secs" => {
                    match value.trim().parse::<u64>() {
                        Ok(secs) if secs <= MAX_DOOR_RELEASE_DELAY_SECS => {
                            config.door_release_delay_secs = secs;
                            let _ = config.save(&data_dir);
                            if door.release_at.is_some() {
                                if secs == 0 {
                                    if door.cancel_release_delay() {
                                        focus_restore_now = true;
                                        notify_door_released = privacy.locked();
                                    }
                                } else {
                                    let cap = Instant::now() + Duration::from_secs(secs);
                                    if let Some(cur) = door.release_at
                                        && cur > cap
                                    {
                                        door.release_at = Some(cap);
                                    }
                                }
                            }
                            notice = Some((
                                Tone::Ok,
                                format!("Unmute delay set to {secs}s"),
                                Instant::now() + Duration::from_secs(3),
                            ));
                        }
                        _ => {
                            notice = Some((
                                Tone::Error,
                                format!(
                                    "Enter a whole number between 0 and {MAX_DOOR_RELEASE_DELAY_SECS} seconds"
                                ),
                                Instant::now() + Duration::from_secs(5),
                            ));
                        }
                    }
                    need_publish = true;
                }
                _ => {}
            },
            Some(Event::Host(HostMessage::HotkeyPressed { id })) => {
                if id == HOTKEY_TOGGLE_MIC
                    && let Some(enable) = toggle_target(mic_state, privacy.locked())
                {
                    handle_mic_command(
                        enable,
                        Some(MicTrigger::Shortcut),
                        &mut door,
                        &privacy,
                        &creds,
                        &config,
                        suspended,
                        &mut command,
                        &mut command_trigger,
                        &mut focus_restore_now,
                    );
                    need_publish = true;
                }
            }
            Some(Event::Host(HostMessage::HotkeyResult { id, ok, error })) => {
                if id == HOTKEY_TOGGLE_MIC {
                    hotkey_error = if ok { None } else { Some(error) };
                    need_publish = true;
                }
            }
            Some(Event::Host(HostMessage::HotkeyRecorded { id, chord })) => {
                if id == HOTKEY_TOGGLE_MIC {
                    config.hotkey = chord.trim().to_owned();
                    hotkey_error = None;
                    let _ = config.save(&data_dir);
                    need_publish = true;
                }
            }
            Some(Event::Host(HostMessage::HaCommand { id, payload })) => {
                let upper = payload.trim().to_ascii_uppercase();
                match id.as_str() {
                    "microphone" => match upper.as_str() {
                        "ON" => handle_mic_command(
                            true,
                            Some(MicTrigger::HomeAssistant),
                            &mut door,
                            &privacy,
                            &creds,
                            &config,
                            suspended,
                            &mut command,
                            &mut command_trigger,
                            &mut focus_restore_now,
                        ),
                        "OFF" => handle_mic_command(
                            false,
                            Some(MicTrigger::HomeAssistant),
                            &mut door,
                            &privacy,
                            &creds,
                            &config,
                            suspended,
                            &mut command,
                            &mut command_trigger,
                            &mut focus_restore_now,
                        ),
                        _ => {}
                    },
                    "door_protection" => match upper.as_str() {
                        "ON" | "OFF" => {
                            let next = upper == "ON";
                            if config.door_protection != next {
                                config.door_protection = next;
                                let _ = config.save(&data_dir);
                                restart_door(&mut door, &creds, &config, suspended, &tx);
                                switch_focus(DoorFocus::Reset);
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
                need_publish = true;
            }
            Some(Event::Host(_)) => {}
            Some(Event::Audio(ev)) => {
                match ev {
                    WatchEvent::Suspended => {
                        suspended = true;
                        restart_door(&mut door, &creds, &config, suspended, &tx);
                    }
                    WatchEvent::Resumed => {
                        suspended = false;
                        restart_door(&mut door, &creds, &config, suspended, &tx);
                    }
                    WatchEvent::Topology => {
                        if let Some(watch) = &mut audio_watch {
                            let _ = watch.refresh(&audio_engine);
                        }
                    }
                    WatchEvent::Changed | WatchEvent::Ready => {}
                    _ => {}
                }
                need_publish = true;
            }
            Some(Event::Door(gen_id, state, status)) => {
                if gen_id == door.generation {
                    let prev_state = door.state;
                    let prev_locked = privacy.locked();
                    door.ha = status;
                    let delay = Duration::from_secs(config.door_release_delay_secs);
                    let transition = door.observe(state, Instant::now(), delay);
                    if prev_state != state {
                        eprintln!(
                            "door: {prev_state:?} -> {state:?} (ha={status:?}, release_delay={}s, transition={transition:?})",
                            config.door_release_delay_secs
                        );
                    }
                    if config.door_protection {
                        match transition {
                            DoorTransition::Opened => {
                                if let Some(target) = config.focus_on_open.clone() {
                                    switch_focus(DoorFocus::Open {
                                        target,
                                        restore: config.restore_focus_on_close,
                                    });
                                }
                                if config.notifications {
                                    send_msg(
                                        &mut out,
                                        &PluginMessage::Notify {
                                            id: "door_open".into(),
                                            title: "Door opened".into(),
                                            message: "Microphones muted for privacy".into(),
                                            sound: false,
                                            actions: Vec::new(),
                                        },
                                    );
                                }
                            }
                            DoorTransition::Released => {
                                focus_restore_now = true;
                                notify_door_released = prev_locked;
                            }
                            DoorTransition::None => {}
                        }
                    }
                    need_publish = true;
                }
            }
            Some(Event::DoorAuthorized(gen_id, req, state)) => {
                let trigger = pending_override_trigger.take();
                if let Some(allowed) = door.finish_enable(
                    gen_id,
                    req,
                    state,
                    config.allow_mic_override && config.door_protection && !suspended,
                ) && allowed
                {
                    command = Some(true);
                    command_trigger = trigger;
                }
                need_publish = true;
            }
            Some(Event::SensorsLoaded(res)) => {
                match res {
                    Ok(list) => {
                        door_sensors = list;
                        notice = Some((
                            Tone::Ok,
                            format!("Loaded {} binary sensors", door_sensors.len()),
                            Instant::now() + Duration::from_secs(4),
                        ));
                    }
                    Err(err) => {
                        notice = Some((
                            Tone::Error,
                            format!("Sensor fetch failed: {err}"),
                            Instant::now() + Duration::from_secs(8),
                        ));
                    }
                }
                need_publish = true;
            }
            Some(Event::TargetsLoaded(res)) => {
                match res {
                    Ok(list) => {
                        focus_targets = list;
                        notice = Some((
                            Tone::Ok,
                            format!("Loaded {} windows/displays", focus_targets.len()),
                            Instant::now() + Duration::from_secs(4),
                        ));
                    }
                    Err(err) => {
                        notice = Some((
                            Tone::Error,
                            format!("Window list failed: {err}"),
                            Instant::now() + Duration::from_secs(8),
                        ));
                    }
                }
                need_publish = true;
            }
            None => {}
        }

        if door.poll_release(Instant::now()) {
            eprintln!("door: release delay expired; restoring microphone");
            focus_restore_now = true;
            notify_door_released = privacy.locked();
            need_publish = true;
        }

        if config.door_protection {
            if focus_restore_now && config.focus_on_open.is_some() {
                switch_focus(DoorFocus::Closed);
            }
            if notify_door_released && config.notifications {
                send_msg(
                    &mut out,
                    &PluginMessage::Notify {
                        id: "door_closed".into(),
                        title: "Door closed".into(),
                        message: if privacy.manual_mute() {
                            "Privacy lock released".into()
                        } else {
                            "Microphones restored".into()
                        },
                        sound: false,
                        actions: Vec::new(),
                    },
                );
            }
        }

        let prev_mic = mic_state;
        let prev_locked = privacy.locked();
        reconcile(
            &audio_engine,
            &mut privacy,
            &door,
            &config,
            suspended,
            command,
            &mut mic_state,
        );
        if mic_state != prev_mic || privacy.locked() != prev_locked {
            eprintln!(
                "mic: state={mic_state:?} locked={} manual_mute={} door={:?}",
                privacy.locked(),
                privacy.manual_mute(),
                door.state
            );
        }

        if let (Some(trigger), Some(enabled)) = (command_trigger, mic_state.ha_enabled()) {
            let should_notify = match trigger {
                MicTrigger::Shortcut => config.notify_shortcut,
                MicTrigger::HomeAssistant => config.notify_ha,
            };
            if should_notify {
                let (id, title, message) = match (trigger, enabled) {
                    (MicTrigger::Shortcut, false) => (
                        "mic_shortcut",
                        "Microphone muted",
                        "Triggered by keyboard shortcut",
                    ),
                    (MicTrigger::Shortcut, true) => (
                        "mic_shortcut",
                        "Microphone unmuted",
                        "Triggered by keyboard shortcut",
                    ),
                    (MicTrigger::HomeAssistant, false) => {
                        ("mic_ha", "Microphone muted", "Triggered by Home Assistant")
                    }
                    (MicTrigger::HomeAssistant, true) => (
                        "mic_ha",
                        "Microphone unmuted",
                        "Triggered by Home Assistant",
                    ),
                };
                send_msg(
                    &mut out,
                    &PluginMessage::Notify {
                        id: id.into(),
                        title: title.into(),
                        message: message.into(),
                        sound: false,
                        actions: Vec::new(),
                    },
                );
            }
        }

        if need_ha_register {
            let snap = UiSnapshot {
                tab,
                door_setup_expanded,
                config: &config,
                creds: &creds,
                mic: mic_state,
                locked: privacy.locked(),
                door_state: door.state,
                ha_status: door.ha,
                door_sensors: &door_sensors,
                sensor_filter: &sensor_filter,
                focus_targets: &focus_targets,
                notice: None,
                hotkey_error: hotkey_error.as_deref(),
            };
            let (badge, _, detail) = status_summary(&snap);
            send_ha_register(&mut out, &config, mic_state, &format!("{badge}: {detail}"));
        }

        if need_publish
            || need_ha_register
            || mic_state != prev_mic
            || privacy.locked() != prev_locked
        {
            publish_all(
                &mut out,
                tab,
                door_setup_expanded,
                &config,
                &creds,
                mic_state,
                privacy.locked(),
                door.state,
                door.ha,
                &door_sensors,
                &sensor_filter,
                &focus_targets,
                &notice,
                &hotkey_error,
                &mut last_ha_mic,
                &mut last_ha_door_prot,
                &mut last_ha_status,
            );
        }
    }
    Ok(())
}
