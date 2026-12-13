//! Coordinates microphone privacy, Home Assistant state and local commands.
mod active_window;
mod audio_events;
mod custom_commands;
mod door;
mod inbound_notify;
mod media_player;
mod media_usage;
mod metrics;
mod mpd;
mod mqtt_protocol;
mod network;
mod network_info;
pub(crate) mod playback;
mod plugin_mqtt;
mod power;
mod power_os;
pub(crate) mod session_os;
mod system;
mod temp_files;

pub(crate) use custom_commands::{execute as run_custom_command, open_url, validate_key_combo};
pub(crate) use door::DoorFocus;
pub use inbound_notify::{InboundNotification, NotificationActionEvent, NotificationButton};
use mqtt_protocol::{apply_category, is_fresh_request_id, mqtt_device, mqtt_origin};
#[cfg(target_os = "macos")]
pub(crate) use network_info::request_macos_location_if_needed;
pub(crate) use power::SHUTDOWN_COUNTDOWN_SECS;
use temp_files::{create_private_temp_file, resolve_ha_resource_url, same_ha_origin};

#[cfg(windows)]
pub(crate) const SENSOR_SERVICE_ARG: &str = metrics::windows_pawnio::SENSOR_SERVICE_ARG;

#[cfg(windows)]
pub(crate) fn run_sensor_service() -> std::process::ExitCode {
    metrics::windows_pawnio::run_sensor_service()
}

use self::{
    active_window::ActiveWindowSensor,
    audio_events::AudioEvents,
    custom_commands::CustomCommands,
    door::{Door, Protection},
    inbound_notify::InboundNotify,
    mqtt_protocol::{Broker, MqttDeadlines, Subscriptions, Topics, discovery_config},
    network::{Network, start_network},
    network_info::NetworkSensor,
    playback::Playback,
    plugin_mqtt::PluginMqtt,
    power::Power,
    system::System,
};
use crate::{
    audio::{self, WatchEvent},
    camera,
    home_assistant::{DoorState, HaStatus, Settings as HaSettings},
    logging::{RetryLog, log},
    mqtt_config::{Config, Entity},
    privacy::{MicState, Privacy},
};
use anyhow::Result;
use rumqttc::{
    Event, Incoming, Outgoing, Publish, PublishOptions, QoS, SubAck, SubscribeFilter,
    SubscribeReasonCode,
};
use std::{
    path::Path,
    sync::{Arc, RwLock, mpsc},
    time::{Duration, Instant, SystemTime},
};

const HA_STATUS: &str = "homeassistant/status";
const Q: QoS = QoS::AtLeastOnce;
const RETAINED: PublishOptions = PublishOptions::new(Q).retained();
#[cfg(not(target_os = "linux"))]
const CAMERA_WATCH_RETRY: Duration = Duration::from_secs(30);
#[cfg(target_os = "linux")]
const LINUX_CAMERA_POLL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MqttStatus {
    NotConfigured,
    Connecting,
    Unreachable,
    ConnectionFailed,
    SubscriptionFailed,
    Connected,
}

impl MqttStatus {
    fn for_config(cfg: &Config) -> Self {
        if cfg.host.is_empty() {
            Self::NotConfigured
        } else {
            Self::Connecting
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub mic: MicState,
    pub capture_active: bool,
    pub capture: audio::Capture,
    pub locked: bool,
    pub mqtt: MqttStatus,
    pub ha: HaStatus,
    pub fresh: bool,
    pub door_protection: bool,
    pub ha_offline: bool,
    pub door_open: bool,
    pub allow_mic_override: bool,
    pub mic_released: bool,
    pub camera: audio::Capture,
    pub suspended: bool,
}
impl Default for Status {
    fn default() -> Self {
        Self {
            mic: MicState::Unknown,
            capture_active: false,
            capture: audio::Capture::default(),
            locked: false,
            mqtt: MqttStatus::NotConfigured,
            ha: HaStatus::NotConfigured,
            fresh: false,
            door_protection: true,
            ha_offline: false,
            door_open: false,
            allow_mic_override: false,
            mic_released: false,
            camera: audio::Capture::default(),
            suspended: false,
        }
    }
}
impl Status {
    pub fn can_unmute(&self) -> bool {
        (!self.locked || (self.allow_mic_override && self.door_open && self.fresh))
            && matches!(self.mic, MicState::Muted | MicState::Mixed)
    }
    pub fn can_quit(&self) -> bool {
        !self.locked
    }
}

#[derive(Debug)]
pub struct StartupStateError;

impl std::fmt::Display for StartupStateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Configuration or saved microphone state needs attention")
    }
}

impl std::error::Error for StartupStateError {}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteActionKind {
    MicMute,
    MicUnmute,
    Power(&'static str),
    ShutdownCountdown(u8),
    ShutdownCancelled,
    CustomCommand(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteActionEvent {
    pub kind: RemoteActionKind,
    pub failed: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Command {
    Mute,
    Unmute,
    Toggle,
    CancelShutdown,
    Quit,
    #[cfg_attr(not(unix), allow(dead_code))]
    Shutdown,
    UpgradeHandoff,
}
type MpdSyncKey = (bool, Option<std::net::IpAddr>, u16, String, String);
type NotifyScriptSyncKey = (bool, String, String);

struct HaSyncState<K> {
    synced: Option<K>,
    generation: u64,
    in_flight: Option<u64>,
    retry_at: Option<Instant>,
    backoff_secs: u64,
}

impl<K: PartialEq> HaSyncState<K> {
    const INITIAL_BACKOFF_SECS: u64 = 15;
    const MAX_BACKOFF_SECS: u64 = 300;

    fn new() -> Self {
        Self {
            synced: None,
            generation: 0,
            in_flight: None,
            retry_at: None,
            backoff_secs: Self::INITIAL_BACKOFF_SECS,
        }
    }

    fn should_run(&self, key: &K, now: Instant) -> bool {
        self.in_flight.is_none()
            && self.synced.as_ref() != Some(key)
            && self.retry_at.is_none_or(|at| now >= at)
    }

    fn start(&mut self) -> u64 {
        self.in_flight = Some(self.generation);
        self.retry_at = None;
        self.generation
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    fn finish(&mut self, generation: u64, key: K, ok: bool, now: Instant) -> bool {
        if self.in_flight == Some(generation) {
            self.in_flight = None;
        }
        if generation != self.generation {
            return false;
        }
        if ok {
            self.synced = Some(key);
            self.retry_at = None;
            self.backoff_secs = Self::INITIAL_BACKOFF_SECS;
        } else {
            self.synced = None;
            self.retry_at = Some(now + Duration::from_secs(self.backoff_secs));
            self.backoff_secs = (self.backoff_secs * 2).min(Self::MAX_BACKOFF_SECS);
        }
        true
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.synced = None;
        self.retry_at = None;
        self.backoff_secs = Self::INITIAL_BACKOFF_SECS;
    }

    fn deadline(&self) -> Option<Instant> {
        self.retry_at
    }
}

pub enum Message {
    RefreshDiscovery,
    NetworkReady(u64),
    Mqtt(u64, Event),
    Disconnected(u64, MqttStatus),
    NetworkStopped(u64),
    Local(Command),
    Reconfigure(Config),
    ReconfigureHa(HaSettings),
    PowerResult(u64, power::Request, Result<()>),
    CustomCommandResult(u64, custom_commands::CustomCommandRequest, Result<()>),
    MediaResult(u64, playback::Media, Result<()>),
    MediaSession(playback::MediaSession),
    LocalMediaChanged,
    LocalMediaError(String),
    MpdAction(playback::Action),
    MpdBindResolved(u64, String, Result<std::net::IpAddr>),
    MpdSyncResult(u64, MpdSyncKey, Result<Option<String>>),
    NotifyScriptSyncResult(u64, NotifyScriptSyncKey, Result<()>),
    Door(u64, DoorState, HaStatus),
    DoorAuthorized(u64, u64, DoorState),
    Metrics(metrics::MetricsSample),
    ActiveWindow(active_window::ActiveWindowSnapshot),
    NetworkInfo(network_info::NetworkSnapshot),
    InboundNotification(InboundNotification),
    NotificationAction(NotificationActionEvent),
    PluginHaRegister(
        crate::plugins::protocol::PluginId,
        Vec<crate::plugins::protocol::HaEntitySpec>,
    ),
    PluginHaState(crate::plugins::protocol::PluginId, String, String),
    PluginHaRemove(crate::plugins::protocol::PluginId),
    PluginSyncLifecycle(Vec<(crate::plugins::protocol::PluginId, String, bool, bool)>),
    RefreshAudio,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    CameraChanged,
    #[cfg(windows)]
    CameraWatchFailed,
    AudioChanged(u64),
    PlaybackChanged(u64),
    AudioWatch(u64, WatchEvent),
}

fn wait_for_event(
    rx: &mpsc::Receiver<Message>,
    deadline: Option<Instant>,
) -> Result<Message, mpsc::RecvTimeoutError> {
    match deadline {
        Some(deadline) => rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
        None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
    }
}

// A mixed or failed readback is never a reason to enable an input.
fn toggle_target(mic: MicState, locked: bool) -> Option<bool> {
    if locked {
        return None;
    }
    match mic {
        MicState::Enabled | MicState::Mixed | MicState::Error => Some(false),
        MicState::Muted => Some(true),
        _ => None,
    }
}

#[derive(PartialEq)]
struct MqttReport {
    microphone: Option<bool>,
    speaker: Option<audio::Output>,
    media_player: Option<(playback::MediaSession, audio::Output)>,
    usage: [Option<audio::Capture>; 2],
}

#[derive(Default)]
struct Logs {
    inbox: RetryLog,
    subscription: RetryLog,
    discovery: RetryLog,
    state: RetryLog,
    audio: RetryLog,
    #[cfg(not(target_os = "linux"))]
    camera: RetryLog,
    system: RetryLog,
    mpd: RetryLog,
    mpd_bind: RetryLog,
    mpd_ha: RetryLog,
    notify_script: RetryLog,
}

#[derive(Default)]
struct Turn {
    read_audio: bool,
    read_output: bool,
    check_camera: bool,
    focus_event: Option<DoorFocus>,
    inbound_notification: Option<InboundNotification>,
    remote_action: Option<RemoteActionEvent>,
    plugin_ha_command: Option<(crate::plugins::protocol::PluginId, String, String)>,
    local: Option<Command>,
    enable_authorized: bool,
    session_event: Option<&'static str>,
}

struct Agent<'a> {
    path: &'a Path,
    tx: mpsc::Sender<Message>,
    cfg: Config,
    privacy: Privacy,
    ha: HaSettings,
    protected: bool,
    door: Door,
    audio: audio::Audio,
    topics: Topics,
    system: System,
    active_window: ActiveWindowSensor,
    network_sensor: NetworkSensor,
    inbound_notify: InboundNotify,
    custom_commands: CustomCommands,
    plugin_mqtt: PluginMqtt,
    read_camera: Box<dyn FnMut() -> audio::Capture>,
    camera: audio::Capture,
    #[cfg(not(target_os = "linux"))]
    camera_watch: Option<camera::Watch>,
    usage: [media_usage::Sensor; 2],
    power: Power,
    playback: Playback,
    mpd_state: Arc<RwLock<mpd::MpdState>>,
    local_player: media_player::LocalPlayer,
    mpd_server: Option<mpd::MpdServer>,
    mpd_server_retry_at: Option<Instant>,
    mpd_server_backoff_secs: u64,
    mpd_bind_ip: Option<std::net::IpAddr>,
    mpd_bind_sync: HaSyncState<String>,
    mpd_ha_sync: HaSyncState<MpdSyncKey>,
    notify_script_sync: HaSyncState<NotifyScriptSyncKey>,
    last_local_ip: Option<String>,
    mpd_device_url: Option<String>,
    generation: u64,
    network: Network,
    broker: Broker,
    restart_network: bool,
    camera_next: Option<Instant>,
    audio_events: AudioEvents,
    next_audio: Option<Instant>,
    audio_retry: Duration,
    fallback_clock: Option<(Instant, SystemTime)>,
    suspended: bool,
    watch_failed_in_sleep: bool,
    observation: (MicState, bool, audio::Capture),
    mqtt_deadlines: MqttDeadlines,
    last_report: Option<MqttReport>,
    last_status: Option<Status>,
    logs: Logs,
    session_ended: bool,
}

impl<'a> Agent<'a> {
    fn new(path: &'a Path, tx: mpsc::Sender<Message>) -> Result<Self> {
        let cfg = Config::load(path).map_err(|e| e.context(StartupStateError))?;
        let privacy = Privacy::load(&path.with_file_name("state.json"))
            .map_err(|e| e.context(StartupStateError))?;
        let ha = match HaSettings::load(path) {
            Ok(settings) => settings,
            Err(error) => {
                log(
                    path,
                    &format!("Home Assistant settings need attention: {error:#}"),
                );
                HaSettings {
                    enabled: Some(true),
                    ..HaSettings::default()
                }
            }
        };
        let protected = ha.enabled.unwrap_or(cfg.door_protection);
        let mut door = Door::new();
        door.restart(&ha, protected, false, &tx);
        let audio = audio::Audio::new()?;
        let topics = Topics::for_node(&cfg.node);
        let system = System::new(&topics.base, path);
        let active_window = ActiveWindowSensor::new(&topics.base);
        let network_sensor = NetworkSensor::new(&topics.base);
        let inbound_notify = InboundNotify::new(&topics.base);
        let custom_commands = CustomCommands::new(&topics.base);
        let plugin_mqtt = PluginMqtt::new(&topics.base);
        let read_camera: Box<dyn FnMut() -> audio::Capture> = Box::new(camera::monitor(tx.clone()));
        let usage = media_usage::Sensor::new(&topics.base);
        let power = Power::new(&topics.base);
        let playback = Playback::new(&topics.base);
        let generation = 0u64;
        let (network, disconnected) = start_network(
            path,
            &cfg,
            &topics.set,
            Power::enabled(&cfg).then_some(power.command_topic.as_str()),
            &topics.availability,
            generation,
            tx.clone(),
        );
        let mpd_device_url = crate::home_assistant::mpd::saved_device_url(path, &ha);
        let local_player = media_player::LocalPlayer::new(ha.clone(), tx.clone());
        let now = Instant::now();
        Ok(Self {
            path,
            tx,
            cfg,
            privacy,
            ha,
            protected,
            door,
            audio,
            topics,
            system,
            active_window,
            network_sensor,
            inbound_notify,
            custom_commands,
            plugin_mqtt,
            read_camera,
            camera: audio::Capture::default(),
            #[cfg(not(target_os = "linux"))]
            camera_watch: None,
            usage,
            power,
            playback,
            mpd_state: Arc::new(RwLock::new(mpd::MpdState::default())),
            local_player,
            mpd_server: None,
            mpd_server_retry_at: None,
            mpd_server_backoff_secs: 5,
            mpd_bind_ip: None,
            mpd_bind_sync: HaSyncState::new(),
            mpd_ha_sync: HaSyncState::new(),
            notify_script_sync: HaSyncState::new(),
            last_local_ip: None,
            mpd_device_url,
            generation,
            network,
            broker: Broker::Offline(disconnected),
            restart_network: false,
            camera_next: cfg!(any(target_os = "macos", windows, target_os = "linux"))
                .then_some(now),
            audio_events: AudioEvents::new(now),
            next_audio: Some(now),
            audio_retry: Duration::from_secs(1),
            fallback_clock: None,
            suspended: false,
            watch_failed_in_sleep: false,
            observation: (MicState::Unknown, false, audio::Capture::default()),
            mqtt_deadlines: MqttDeadlines {
                subscribe: now,
                discovery: None,
                publish_state: None,
            },
            last_report: None,
            last_status: None,
            logs: Logs::default(),
            session_ended: false,
        })
    }

    fn restart_network_if_ready(&mut self) -> Result<()> {
        if self.restart_network && (self.network.finished() || !self.network.is_online()) {
            if self.network.finished() {
                self.network
                    .join()
                    .map_err(|_| anyhow::anyhow!("MQTT worker panicked"))?;
            } else {
                // Detach stalled offline connect worker; generation filtering ignores stale events.
                self.network.stop();
            }
            let (replacement, disconnected) = start_network(
                self.path,
                &self.cfg,
                &self.topics.set,
                Power::enabled(&self.cfg).then_some(self.power.command_topic.as_str()),
                &self.topics.availability,
                self.generation,
                self.tx.clone(),
            );
            self.network = replacement;
            self.broker = Broker::Offline(disconnected);
            self.restart_network = false;
        }
        Ok(())
    }

    fn next_deadline(&self) -> Option<Instant> {
        [
            self.next_audio,
            self.audio_events.deadline().filter(|_| !self.suspended),
            self.mqtt_deadlines.next(self.broker),
            self.door.release_at,
            self.camera_next,
            self.power.deadline().filter(|_| !self.suspended),
            self.playback.deadline().filter(|_| !self.suspended),
            self.system.deadline(
                self.mqtt_deadlines.discovery.is_some()
                    || !self.broker.subscribed()
                    || self.suspended,
            ),
            self.active_window.deadline(
                self.cfg.active_window_enabled() && self.broker.subscribed() && !self.suspended,
            ),
            self.network_sensor.deadline(
                self.cfg.exposes(Entity::Network) && self.broker.subscribed() && !self.suspended,
            ),
            self.mpd_server_retry_at.filter(|_| !self.suspended),
            self.mpd_bind_sync.deadline().filter(|_| !self.suspended),
            self.mpd_ha_sync.deadline().filter(|_| !self.suspended),
            self.notify_script_sync
                .deadline()
                .filter(|_| !self.suspended),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    #[allow(clippy::too_many_arguments)]
    fn step(
        &mut self,
        event: Result<Message, mpsc::RecvTimeoutError>,
        now: Instant,
        wall: SystemTime,
        update: &mut impl FnMut(Status),
        switch_focus: &mut impl FnMut(DoorFocus),
        notify: &mut impl FnMut(InboundNotification),
        on_remote_action: &mut impl FnMut(RemoteActionEvent),
        on_plugin_ha_command: &mut impl FnMut(crate::plugins::protocol::PluginId, String, String),
    ) -> Result<bool> {
        let mut turn = Turn {
            read_audio: is_due(self.next_audio, now),
            read_output: is_due(self.next_audio, now),
            ..Turn::default()
        };

        // This heuristic is only valid when the compatibility timer was running.
        let gap = self
            .fallback_clock
            .is_some_and(|(previous, previous_wall)| {
                now.duration_since(previous) > Duration::from_secs(4)
                    || wall.duration_since(previous_wall).unwrap_or_default()
                        > Duration::from_secs(4)
            });
        if gap {
            self.door.restart(
                &self.ha,
                self.protected && !self.suspended,
                self.suspended,
                &self.tx,
            );
            turn.read_audio = true;
        }

        if self.network.take_overflow() && !self.restart_network {
            self.logs
                .inbox
                .failure(self.path, format_args!("MQTT inbox full"));
            self.network.stop();
            self.broker = Broker::Offline(MqttStatus::Connecting);
            self.mqtt_deadlines.discovery = None;
            self.last_report = None;
            self.generation = self.generation.wrapping_add(1);
            self.restart_network = true;
            turn.read_audio = true;
        }

        let event = match event {
            Ok(Message::NetworkReady(g)) if g == self.generation && !self.restart_network => self
                .network
                .try_recv()
                .map_err(|_| mpsc::RecvTimeoutError::Timeout),
            Ok(Message::AudioChanged(g)) => self
                .audio_events
                .take_changes(g)
                .map(|event| Message::AudioWatch(g, event))
                .ok_or(mpsc::RecvTimeoutError::Timeout),
            other => other,
        };

        if matches!(
            self.broker.subscriptions(),
            Some(Subscriptions::Queued | Subscriptions::Sent(_))
        ) && now >= self.mqtt_deadlines.subscribe
        {
            self.broker.set_subscriptions(Subscriptions::Rejected);
            let _ = self
                .network
                .client
                .try_publish(&self.topics.availability, "offline", RETAINED);
            log(
                self.path,
                "MQTT subscription acknowledgment timed out; reconnect to retry",
            );
        }

        self.handle_message(event, now, &mut turn)?;

        if matches!(
            turn.local,
            Some(Command::UpgradeHandoff | Command::Shutdown)
        ) {
            return Ok(true);
        }

        if let Some(event) = turn.session_event.filter(|_| {
            self.cfg.exposes(Entity::Session) && self.broker.subscribed() && !self.session_ended
        }) {
            match self.system.event(&self.network.client, event) {
                Ok(()) => self.session_ended = true,
                Err(error) => log(
                    self.path,
                    &format!("Could not queue desktop session event: {error:#}"),
                ),
            }
        }
        if !self.suspended {
            self.audio_events
                .maintain(&self.audio, &self.tx, self.path, now);
        }

        self.maintain_mqtt(now, wall);

        if is_due(self.door.release_at, now) {
            self.door.release_at = None;
            turn.read_audio = true;
        }
        let ha_offline = self.protected && !self.suspended && self.door.state == DoorState::Offline;
        let fresh = self.door.reachable_state(self.suspended);
        let door_open = self.protected && !self.suspended && self.door.state == DoorState::Open;
        let override_allowed = self.ha.allow_mic_override && door_open;
        let protection = self
            .door
            .apply_privacy(&mut self.privacy, self.protected, self.suspended);

        self.poll_camera(now, turn.check_camera);
        self.update_audio(now, wall, protection, override_allowed, &turn);

        let output_needed = self.cfg.exposes(Entity::MediaPlayer)
            || ((self.cfg.exposes(Entity::SpeakerMute) || self.cfg.exposes(Entity::SpeakerVolume))
                && self.broker.subscribed()
                && self.playback.subscribed);
        if turn.read_output && output_needed {
            self.playback.output = if self.suspended {
                audio::Output::default()
            } else {
                self.audio.output().unwrap_or_default()
            };
        }
        self.maintain_mpd(now);
        self.maintain_notify_script(now);

        if matches!(turn.local, Some(Command::Quit))
            && (protection.allows_restore() || protection.allows_manual_control())
        {
            return Ok(true);
        }

        if let Some(event) = turn.focus_event {
            switch_focus(event);
        }
        if let Some(alert) = turn.inbound_notification {
            notify(alert);
        }
        if let Some(remote) = turn.remote_action {
            on_remote_action(remote);
        }
        if let Some((plugin_id, entity_id, payload)) = turn.plugin_ha_command {
            on_plugin_ha_command(plugin_id, entity_id, payload);
        }
        if !self.suspended {
            let client = self.broker.subscribed().then_some(&self.network.client);
            if let Some(remote) = self
                .power
                .tick(now, self.path, client, self.generation, &self.tx)
            {
                on_remote_action(remote);
            }
        }
        if !self.suspended {
            let client = self.broker.subscribed().then_some(&self.network.client);
            if let Some(remote) = self
                .power
                .tick(now, self.path, client, self.generation, &self.tx)
            {
                on_remote_action(remote);
            }
        }
        let (mic, capture_active, capture) = &self.observation;
        let status = Status {
            mic: *mic,
            capture_active: *capture_active,
            capture: capture.clone(),
            locked: self.privacy.locked(),
            mqtt: self.broker.status(),
            ha: self.door.ha,
            fresh,
            door_protection: self.protected,
            ha_offline,
            door_open,
            allow_mic_override: self.ha.allow_mic_override,
            mic_released: self.door.mic_released,
            camera: self.camera.clone(),
            suspended: self.suspended,
        };
        if self.last_status.as_ref() != Some(&status) {
            update(status.clone());
            self.last_status = Some(status);
        }

        self.publish_state(now);
        Ok(false)
    }

    fn handle_message(
        &mut self,
        event: Result<Message, mpsc::RecvTimeoutError>,
        now: Instant,
        turn: &mut Turn,
    ) -> Result<()> {
        match event {
            Ok(Message::Mqtt(g, Event::Incoming(Incoming::ConnAck(_)))) if g == self.generation => {
                self.broker = Broker::online();
                self.power.subscribed = false;
                self.playback.subscribed = false;
                self.inbound_notify.subscribed = false;
                self.custom_commands.subscribed = false;
                self.plugin_mqtt.subscribed = false;
                self.last_report = None;
                self.mqtt_deadlines.publish_state = None;
                self.mqtt_deadlines.subscribe = now;
                self.mqtt_deadlines.discovery = Some(now);
                self.mpd_bind_sync.invalidate();
            }
            Ok(Message::Mqtt(g, Event::Outgoing(Outgoing::Subscribe(packet))))
                if g == self.generation
                    && self.broker.subscriptions() == Some(Subscriptions::Queued) =>
            {
                self.broker.set_subscriptions(Subscriptions::Sent(packet));
            }
            Ok(Message::Mqtt(g, Event::Incoming(Incoming::SubAck(ack))))
                if g == self.generation
                    && self.broker.subscriptions() == Some(Subscriptions::Sent(ack.pkid)) =>
            {
                self.handle_mqtt_suback(&ack, turn);
            }
            Ok(Message::Mqtt(g, Event::Incoming(Incoming::Publish(p)))) if g == self.generation => {
                self.handle_mqtt_publish(&p, now, turn);
            }
            Ok(Message::PowerResult(g, request, result)) => {
                if result.is_err() {
                    turn.remote_action = Some(RemoteActionEvent {
                        kind: RemoteActionKind::Power(request.label()),
                        failed: true,
                    });
                }
                self.power.finish(
                    self.path,
                    (g == self.generation && self.broker.subscribed())
                        .then_some(&self.network.client),
                    request,
                    result,
                );
            }
            Ok(Message::CustomCommandResult(g, request, result)) => {
                let name = self
                    .cfg
                    .custom_commands
                    .iter()
                    .find(|cmd| cmd.id == request.command)
                    .map(|cmd| cmd.name.clone())
                    .unwrap_or_else(|| request.command.clone());
                turn.remote_action = Some(RemoteActionEvent {
                    kind: RemoteActionKind::CustomCommand(name),
                    failed: result.is_err(),
                });
                self.custom_commands.finish(
                    self.path,
                    (g == self.generation && self.broker.subscribed())
                        .then_some(&self.network.client),
                    request,
                    result,
                );
            }
            Ok(Message::MediaResult(g, action, result)) => {
                self.playback.finish(
                    self.path,
                    (g == self.generation && self.broker.subscribed() && self.playback.subscribed)
                        .then_some(&self.network.client),
                    action,
                    result,
                );
                self.playback.request_session_refresh(now);
            }
            Ok(Message::MediaSession(session)) if self.cfg.exposes(Entity::MediaPlayer) => {
                self.playback.session = session;
            }
            Ok(Message::LocalMediaChanged) => {
                // Triggers the loop turn to republish `sensor.<node>_media_player` if changed.
            }
            Ok(Message::LocalMediaError(error)) => {
                log(self.path, &error);
            }
            Ok(Message::MpdBindResolved(generation, ha_url, result)) => {
                let current = self.mpd_bind_sync.is_current(generation);
                let ok = match result {
                    Ok(ip) => {
                        if current && self.ha.url == ha_url {
                            self.mpd_bind_ip = Some(ip);
                            self.logs.mpd_bind.recovered();
                        }
                        true
                    }
                    Err(error) => {
                        if current {
                            self.logs.mpd_bind.failure(
                                self.path,
                                format_args!(
                                    "Could not determine local IP for MPD server: {error:#}"
                                ),
                            );
                        }
                        false
                    }
                };
                self.mpd_bind_sync.finish(generation, ha_url, ok, now);
            }
            Ok(Message::MpdSyncResult(generation, key, result)) => match result {
                Ok(url) => {
                    if self.mpd_ha_sync.finish(generation, key, true, now) {
                        self.logs.mpd_ha.recovered();
                        if self.mpd_device_url != url {
                            self.mpd_device_url = url;
                            if self.broker.subscribed() {
                                self.mqtt_deadlines.discovery = Some(now);
                            }
                        }
                    }
                }
                Err(error) => {
                    if self.mpd_ha_sync.finish(generation, key, false, now) {
                        self.logs.mpd_ha.failure(
                            self.path,
                            format_args!("Home Assistant MPD media player: {error:#}"),
                        );
                    }
                }
            },
            Ok(Message::NotifyScriptSyncResult(generation, key, result)) => match result {
                Ok(()) => {
                    if self.notify_script_sync.finish(generation, key, true, now) {
                        self.logs.notify_script.recovered();
                    }
                }
                Err(error) => {
                    if self.notify_script_sync.finish(generation, key, false, now) {
                        self.logs.notify_script.failure(
                            self.path,
                            format_args!("Home Assistant notification script: {error:#}"),
                        );
                    }
                }
            },
            Ok(Message::MpdAction(action))
                if self.cfg.exposes(Entity::MediaPlayer) && !self.suspended =>
            {
                match action {
                    playback::Action::Output(command) => {
                        if let Err(error) = self.audio.set_output(command) {
                            log(self.path, &format!("Speaker control: {error:#}"));
                        }
                        turn.read_output = true;
                    }
                    playback::Action::Media(media) => {
                        let client = (self.broker.subscribed() && self.playback.subscribed)
                            .then_some(&self.network.client);
                        self.playback
                            .start(media, client, self.generation, &self.tx);
                    }
                }
            }
            Ok(Message::Disconnected(g, status)) if g == self.generation => {
                self.broker = Broker::Offline(status);
                self.mqtt_deadlines.discovery = None;
                self.last_report = None;
            }
            Ok(Message::NetworkStopped(g)) if g == self.network.generation() => {
                self.network
                    .join()
                    .map_err(|_| anyhow::anyhow!("MQTT worker panicked"))?;
                if !self.restart_network && !self.suspended {
                    self.broker = Broker::Offline(MqttStatus::ConnectionFailed);
                    self.mqtt_deadlines.discovery = None;
                    self.last_report = None;
                    log(
                        self.path,
                        "MQTT network worker stopped; local mute continues. Retry from Settings to reconnect.",
                    );
                }
            }
            Ok(Message::Reconfigure(mut new_cfg)) if self.cfg.node == new_cfg.node => {
                if new_cfg.remote_shutdown != Some(true)
                    && self.power.cancel_shutdown(
                        self.path,
                        self.broker.subscribed().then_some(&self.network.client),
                        self.generation,
                    )
                {
                    turn.remote_action = Some(RemoteActionEvent {
                        kind: RemoteActionKind::ShutdownCancelled,
                        failed: false,
                    });
                }
                if new_cfg.mpd_password.is_empty() && !self.cfg.mpd_password.is_empty() {
                    new_cfg.mpd_password = self.cfg.mpd_password.clone();
                }
                self.network.stop();
                self.generation = self.generation.wrapping_add(1);
                self.cfg = new_cfg;
                self.restart_network = true;
                self.broker = Broker::Offline(MqttStatus::for_config(&self.cfg));
                self.mqtt_deadlines.discovery = None;
                self.last_report = None;
                self.mqtt_deadlines.publish_state = None;
                turn.read_audio = true;
                self.logs.inbox.recovered();
            }
            Ok(Message::RefreshDiscovery) if self.broker.subscribed() => {
                self.mqtt_deadlines.discovery = Some(now);
                turn.read_output = true;
            }
            Ok(Message::ReconfigureHa(settings)) if self.ha != settings => {
                let watch_changed = self.ha.url != settings.url
                    || self.ha.token != settings.token
                    || self.ha.door != settings.door
                    || self.ha.enabled != settings.enabled;
                let mic_override_changed =
                    self.ha.allow_mic_override != settings.allow_mic_override;
                if watch_changed
                    || self.ha.focus_on_open != settings.focus_on_open
                    || self.ha.restore_focus_on_close != settings.restore_focus_on_close
                {
                    turn.focus_event = Some(DoorFocus::Reset);
                }
                self.ha = settings;
                self.mpd_bind_ip = None;
                self.mpd_server_retry_at = None;
                self.mpd_server_backoff_secs = 5;
                self.mpd_bind_sync.invalidate();
                self.mpd_ha_sync.invalidate();
                self.notify_script_sync.invalidate();
                self.protected = self.ha.enabled.unwrap_or(self.cfg.door_protection);
                if watch_changed {
                    self.door.restart(
                        &self.ha,
                        self.protected && !self.suspended,
                        self.suspended,
                        &self.tx,
                    );
                } else if mic_override_changed && !self.ha.allow_mic_override {
                    self.door.revoke_override();
                }
                turn.read_audio |= watch_changed || mic_override_changed;
            }
            Ok(Message::Door(generation, state, status))
                if generation == self.door.generation && !self.suspended =>
            {
                let became_connected = self.door.ha != status && status == HaStatus::Connected;
                self.door.ha = status;
                if became_connected {
                    self.mpd_bind_sync.invalidate();
                }
                if self.protected {
                    let closed = state == DoorState::Closed && self.door.state != state;
                    if self.door.observe(state, now) {
                        turn.focus_event =
                            self.ha.focus_on_open.clone().map(|target| DoorFocus::Open {
                                target,
                                restore: self.ha.restore_focus_on_close,
                            });
                    } else if closed
                        && self.ha.restore_focus_on_close
                        && self.ha.focus_on_open.is_some()
                    {
                        turn.focus_event = Some(DoorFocus::Closed);
                    }
                    turn.read_audio = true;
                }
            }
            Ok(Message::DoorAuthorized(generation, request, state)) => {
                if let Some(confirmed) = self.door.finish_enable(
                    generation,
                    request,
                    state,
                    self.ha.allow_mic_override && self.protected && !self.suspended,
                ) {
                    if confirmed {
                        turn.enable_authorized = true;
                        turn.local = Some(Command::Unmute);
                    } else {
                        log(
                            self.path,
                            "Unmute cancelled: Home Assistant did not confirm the expected door state",
                        );
                        self.door.restart(
                            &self.ha,
                            self.protected && !self.suspended,
                            self.suspended,
                            &self.tx,
                        );
                    }
                    turn.read_audio = true;
                }
            }
            Ok(Message::Metrics(sample)) if self.cfg.exposes_metrics() => {
                if self.system.receive(sample) && self.broker.subscribed() {
                    self.mqtt_deadlines.discovery = Some(now);
                }
            }
            Ok(Message::ActiveWindow(snapshot)) if self.cfg.active_window_enabled() => {
                self.active_window.receive(snapshot);
            }
            Ok(Message::NetworkInfo(snapshot)) if self.cfg.exposes(Entity::Network) => {
                if snapshot.local_ip != self.last_local_ip {
                    self.last_local_ip.clone_from(&snapshot.local_ip);
                    self.mpd_bind_ip = None;
                    self.mpd_bind_sync.invalidate();
                    self.mpd_ha_sync.invalidate();
                    if !self.suspended && !self.broker.subscribed() {
                        self.network.wake();
                    }
                }
                self.network_sensor.receive(snapshot);
            }
            Ok(Message::InboundNotification(alert))
                if InboundNotify::enabled(&self.cfg) && !self.suspended =>
            {
                turn.inbound_notification = Some(alert);
            }
            Ok(Message::NotificationAction(event))
                if InboundNotify::enabled(&self.cfg)
                    && self.broker.subscribed()
                    && self.inbound_notify.subscribed =>
            {
                self.inbound_notify
                    .publish_action(&self.network.client, self.path, &event);
            }
            Ok(Message::PluginHaRegister(plugin_id, entities)) => {
                let client = self.broker.subscribed().then_some(&self.network.client);
                self.plugin_mqtt.register(
                    plugin_id,
                    entities,
                    client,
                    &self.cfg,
                    &self.topics.availability,
                    self.path,
                );
            }
            Ok(Message::PluginHaState(plugin_id, entity_id, state)) => {
                let client = self.broker.subscribed().then_some(&self.network.client);
                self.plugin_mqtt
                    .update_state(&plugin_id, &entity_id, state, client, self.path);
            }
            Ok(Message::PluginHaRemove(plugin_id)) => {
                let client = self.broker.subscribed().then_some(&self.network.client);
                self.plugin_mqtt.remove_plugin(
                    &plugin_id,
                    client,
                    &self.cfg,
                    &self.topics.availability,
                    self.path,
                );
            }
            Ok(Message::PluginSyncLifecycle(plugins)) => {
                let client = self.broker.subscribed().then_some(&self.network.client);
                self.plugin_mqtt.sync_lifecycle(
                    plugins,
                    client,
                    &self.cfg,
                    &self.topics.availability,
                    self.path,
                );
            }
            Ok(Message::Local(Command::CancelShutdown)) => {
                let client = self.broker.subscribed().then_some(&self.network.client);
                if self
                    .power
                    .cancel_shutdown(self.path, client, self.generation)
                {
                    turn.remote_action = Some(RemoteActionEvent {
                        kind: RemoteActionKind::ShutdownCancelled,
                        failed: false,
                    });
                }
            }
            Ok(Message::Local(cmd)) => {
                turn.local = Some(cmd);
                if !matches!(cmd, Command::UpgradeHandoff | Command::Shutdown) {
                    turn.read_audio = true;
                }
            }
            Ok(Message::RefreshAudio) => turn.read_audio = true,
            Ok(Message::CameraChanged) => turn.check_camera = true,
            #[cfg(windows)]
            Ok(Message::CameraWatchFailed) => {
                self.camera_watch = None;
                self.camera_next = Some(now + CAMERA_WATCH_RETRY);
                self.camera = (self.read_camera)();
            }
            Ok(Message::PlaybackChanged(g)) if self.audio_events.take_playback(g) => {
                turn.read_output = true;
            }
            Ok(Message::AudioWatch(g, event)) if self.audio_events.accepts(g) => {
                self.handle_audio_watch(event, now, turn);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("Agent event channel stopped")
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_mqtt_suback(&mut self, ack: &SubAck, turn: &mut Turn) {
        let with_power = Power::enabled(&self.cfg);
        let with_playback = self.cfg.playback_enabled();
        let with_notify = InboundNotify::enabled(&self.cfg);
        let with_commands = CustomCommands::enabled(&self.cfg);
        let required_count = 1 + usize::from(self.cfg.exposes(Entity::Microphone));
        let power_index = required_count;
        let playback_index = power_index + usize::from(with_power);
        let notify_index = playback_index + usize::from(with_playback);
        let commands_index = notify_index + usize::from(with_notify);
        let plugins_index = commands_index + usize::from(with_commands);
        let total = plugins_index + 1;
        let codes = ack.return_codes.as_slice();
        let complete = codes.len() == total;
        self.power.subscribed = complete
            && with_power
            && codes[power_index] == SubscribeReasonCode::Success(QoS::AtMostOnce);
        self.playback.subscribed =
            complete && with_playback && codes[playback_index] == SubscribeReasonCode::Success(Q);
        self.inbound_notify.subscribed =
            complete && with_notify && codes[notify_index] == SubscribeReasonCode::Success(Q);
        self.custom_commands.subscribed = complete
            && with_commands
            && codes[commands_index] == SubscribeReasonCode::Success(QoS::AtMostOnce);
        self.plugin_mqtt.subscribed =
            complete && codes[plugins_index] == SubscribeReasonCode::Success(QoS::AtMostOnce);
        let required = if complete {
            &codes[..required_count]
        } else {
            &[]
        };
        if with_power && !self.power.subscribed {
            log(
                self.path,
                "MQTT broker rejected the power command topic; check topic permissions",
            );
        }
        if with_playback && !self.playback.subscribed {
            log(
                self.path,
                "MQTT broker rejected the playback command topic; check topic permissions",
            );
        }
        if with_notify && !self.inbound_notify.subscribed {
            log(
                self.path,
                "MQTT broker rejected the notification topic; check topic permissions",
            );
        }
        if with_commands && !self.custom_commands.subscribed {
            log(
                self.path,
                "MQTT broker rejected the custom commands topic; check topic permissions",
            );
        }
        if !self.plugin_mqtt.subscribed {
            log(
                self.path,
                "MQTT broker rejected the plugin commands topic; check topic permissions",
            );
        }
        let subscriptions =
            Subscriptions::Sent(ack.pkid).acknowledge(ack.pkid, required, required_count);
        self.broker.set_subscriptions(subscriptions);
        if subscriptions == Subscriptions::Active {
            turn.read_audio = true;
            turn.read_output = true;
        } else {
            log(
                self.path,
                "MQTT broker rejected a required subscription or QoS; check topic permissions and reconnect",
            );
            let _ = self
                .network
                .client
                .try_publish(&self.topics.availability, "offline", RETAINED);
        }
    }

    fn handle_mqtt_publish(&mut self, p: &Publish, now: Instant, turn: &mut Turn) {
        if self.cfg.exposes(Entity::Microphone)
            && p.topic == self.topics.set
            && !p.retain
            && self.broker.subscribed()
        {
            turn.local = match p.payload.as_ref() {
                b"OFF" => {
                    turn.remote_action = Some(RemoteActionEvent {
                        kind: RemoteActionKind::MicMute,
                        failed: false,
                    });
                    Some(Command::Mute)
                }
                b"ON" => {
                    turn.remote_action = Some(RemoteActionEvent {
                        kind: RemoteActionKind::MicUnmute,
                        failed: false,
                    });
                    Some(Command::Unmute)
                }
                _ => None,
            };
            if turn.local.is_some() {
                self.last_report = None;
                turn.read_audio = true;
            }
        } else if p.topic == HA_STATUS && !p.retain && p.payload.as_ref() == b"online" {
            self.last_report = None;
            self.mqtt_deadlines.discovery = Some(now);
            self.mpd_bind_sync.invalidate();
            self.mpd_ha_sync.invalidate();
            self.notify_script_sync.invalidate();
            turn.read_output = true;
        } else if p.topic == self.power.command_topic
            && self.broker.subscribed()
            && self.power.subscribed
            && !self.suspended
        {
            if let Some(kind) = self.power.start(
                p,
                &self.cfg,
                self.path,
                &self.network.client,
                self.generation,
                &self.tx,
                now,
            ) {
                turn.remote_action = Some(RemoteActionEvent {
                    kind,
                    failed: false,
                });
            }
        } else if p.topic == self.playback.command_topic
            && self.broker.subscribed()
            && self.playback.subscribed
            && !self.suspended
            && !p.retain
        {
            match playback::parse(&p.payload) {
                Some(playback::Action::Output(command))
                    if self.cfg.exposes(Entity::MediaPlayer)
                        || self.cfg.exposes(match command {
                            audio::OutputCommand::Mute(_) => Entity::SpeakerMute,
                            audio::OutputCommand::Volume(_) => Entity::SpeakerVolume,
                        }) =>
                {
                    if let Err(error) = self.audio.set_output(command) {
                        log(self.path, &format!("Speaker control: {error:#}"));
                    }
                    turn.read_output = true;
                }
                Some(playback::Action::Media(action))
                    if action.allowed(&self.cfg) && p.qos == QoS::AtMostOnce =>
                {
                    if self.handle_local_media_action(action) {
                        self.playback
                            .finish(self.path, Some(&self.network.client), action, Ok(()));
                    } else {
                        self.playback.start(
                            action,
                            Some(&self.network.client),
                            self.generation,
                            &self.tx,
                        );
                    }
                }
                _ => {}
            }
        } else if p.topic == self.inbound_notify.command_topic
            && self.broker.subscribed()
            && self.inbound_notify.subscribed
            && !self.suspended
        {
            self.inbound_notify
                .handle_publish(p, &self.ha, self.path, &self.tx);
        } else if p.topic == self.custom_commands.command_topic
            && self.broker.subscribed()
            && self.custom_commands.subscribed
            && !self.suspended
        {
            self.custom_commands.start(
                p,
                &self.cfg,
                self.path,
                &self.network.client,
                self.generation,
                &self.tx,
            );
        } else if self.broker.subscribed()
            && !self.suspended
            && let Some(cmd) = self.plugin_mqtt.parse_command(p)
        {
            turn.plugin_ha_command = Some(cmd);
        }
    }

    fn handle_audio_watch(&mut self, event: WatchEvent, now: Instant, turn: &mut Turn) {
        match event {
            WatchEvent::Ready => {
                self.audio_events.ready();
                turn.read_audio = true;
                turn.read_output = true;
            }
            WatchEvent::Failed if self.suspended => self.watch_failed_in_sleep = true,
            WatchEvent::Failed => {
                self.audio_events
                    .failed(self.path, now, format_args!("subscription stopped"));
                turn.read_audio = true;
            }
            WatchEvent::PowerReady => self.audio_events.set_power_ready(true),
            WatchEvent::PowerLost | WatchEvent::Suspended | WatchEvent::Resumed => {
                let was_suspended = self.suspended;
                self.suspended = event == WatchEvent::Suspended;
                if event == WatchEvent::PowerLost {
                    self.audio_events.set_power_ready(false);
                }
                if self.suspended && !was_suspended {
                    self.network.stop();
                    self.generation = self.generation.wrapping_add(1);
                    self.broker = Broker::Offline(MqttStatus::for_config(&self.cfg));
                    self.mqtt_deadlines.discovery = None;
                    self.mqtt_deadlines.publish_state = None;
                    self.last_report = None;
                    self.restart_network = false;
                } else if !self.suspended
                    && (was_suspended || event == WatchEvent::Resumed)
                    && !self.cfg.host.is_empty()
                {
                    self.network.stop();
                    self.generation = self.generation.wrapping_add(1);
                    self.restart_network = true;
                    self.broker = Broker::Offline(MqttStatus::Connecting);
                    self.mqtt_deadlines.discovery = None;
                    self.mqtt_deadlines.publish_state = None;
                    self.last_report = None;
                }
                if !self.suspended && std::mem::take(&mut self.watch_failed_in_sleep) {
                    self.audio_events.failed(
                        self.path,
                        now,
                        format_args!("subscription stopped during sleep"),
                    );
                } else if event == WatchEvent::Resumed {
                    let _ = self.audio_events.refresh(&self.audio, self.path, now);
                    self.mpd_bind_ip = None;
                    self.mpd_server_retry_at = None;
                    self.mpd_server_backoff_secs = 5;
                    self.mpd_bind_sync.invalidate();
                    self.mpd_ha_sync.invalidate();
                    self.notify_script_sync.invalidate();
                }
                self.door.restart(
                    &self.ha,
                    self.protected && !self.suspended,
                    self.suspended,
                    &self.tx,
                );
                self.camera_next = (!self.suspended).then_some(now);
                if self.suspended {
                    self.power.cancel_shutdown(self.path, None, self.generation);
                    self.observation.1 = false;
                    self.observation.2 = audio::Capture::default();
                    self.camera = audio::Capture::default();
                    self.active_window.clear();
                    self.read_camera = Box::new(camera::monitor(self.tx.clone()));
                    #[cfg(not(target_os = "linux"))]
                    {
                        self.camera_watch = None;
                    }
                } else {
                    #[cfg(not(target_os = "linux"))]
                    {
                        self.camera_watch = None;
                    }
                }
                self.last_report = None;
                turn.read_audio = !self.suspended;
                turn.read_output = true;
            }
            WatchEvent::Changed | WatchEvent::Topology => {
                if event == WatchEvent::Topology && !self.suspended {
                    let _ = self.audio_events.refresh(&self.audio, self.path, now);
                    turn.read_output = true;
                }
                turn.read_audio = true;
            }
            WatchEvent::Playback => turn.read_output = true,
            #[cfg(not(windows))]
            WatchEvent::SessionEnding => turn.session_event = Some("session_end"),
            #[cfg(windows)]
            WatchEvent::LoggedOut => turn.session_event = Some("logout"),
            WatchEvent::SessionLocked => self.system.observe_lock(true),
            WatchEvent::SessionUnlocked => self.system.observe_lock(false),
        }
    }

    fn maintain_mqtt(&mut self, now: Instant, wall: SystemTime) {
        self.sync_mqtt_subscriptions(now);
        self.publish_mqtt_discovery(now);
        self.maintain_telemetry(now, wall);
    }

    fn sync_mqtt_subscriptions(&mut self, now: Instant) {
        if self.broker.subscriptions() != Some(Subscriptions::Needed)
            || now < self.mqtt_deadlines.subscribe
        {
            return;
        }
        let filters = std::iter::once(HA_STATUS)
            .chain(
                self.cfg
                    .exposes(Entity::Microphone)
                    .then_some(self.topics.set.as_str()),
            )
            .map(|topic| SubscribeFilter::new(topic.into(), Q))
            .chain(
                Power::enabled(&self.cfg).then(|| {
                    SubscribeFilter::new(self.power.command_topic.clone(), QoS::AtMostOnce)
                }),
            )
            .chain(
                self.cfg
                    .playback_enabled()
                    .then(|| SubscribeFilter::new(self.playback.command_topic.clone(), Q)),
            )
            .chain(
                InboundNotify::enabled(&self.cfg)
                    .then(|| SubscribeFilter::new(self.inbound_notify.command_topic.clone(), Q)),
            )
            .chain(CustomCommands::enabled(&self.cfg).then(|| {
                SubscribeFilter::new(self.custom_commands.command_topic.clone(), QoS::AtMostOnce)
            }))
            .chain(std::iter::once(SubscribeFilter::new(
                self.plugin_mqtt.command_wildcard.clone(),
                QoS::AtMostOnce,
            )));
        match self.network.client.try_subscribe_many(filters) {
            Ok(()) => {
                self.logs.subscription.recovered();
                self.broker.set_subscriptions(Subscriptions::Queued);
            }
            Err(error) => self.logs.subscription.failure(
                self.path,
                format_args!("MQTT subscription failed to queue: {error:#}"),
            ),
        }
        self.mqtt_deadlines.subscribe = now + Duration::from_secs(5);
    }

    fn publish_mqtt_discovery(&mut self, now: Instant) {
        if !self.broker.subscribed() || !is_due(self.mqtt_deadlines.discovery, now) {
            return;
        }
        let publish = (|| -> Result<()> {
            self.network.client.try_publish(
                &self.topics.discovery,
                if self.cfg.exposes(Entity::Microphone) {
                    discovery_config(
                        &self.cfg,
                        &self.topics.set,
                        &self.topics.state,
                        &self.topics.availability,
                    )
                } else {
                    String::new()
                },
                RETAINED,
            )?;
            self.power.discover(
                &self.network.client,
                &self.cfg,
                &self.topics.availability,
                crate::home_assistant::wake_registration::power_ready(self.path, &self.cfg),
            )?;
            self.playback.discover(
                &self.network.client,
                &self.cfg,
                &self.topics.availability,
                self.mpd_device_url.as_deref(),
            )?;
            for sensor in &self.usage {
                sensor.discover(&self.network.client, &self.cfg, &self.topics.availability)?;
            }
            self.system
                .discover(&self.network.client, &self.cfg, &self.topics.availability)?;
            self.active_window.discover(
                &self.network.client,
                &self.cfg,
                &self.topics.availability,
            )?;
            self.network_sensor.discover(
                &self.network.client,
                &self.cfg,
                &self.topics.availability,
            )?;
            self.inbound_notify.discover(
                &self.network.client,
                &self.cfg,
                &self.topics.availability,
            )?;
            self.custom_commands.discover(
                &self.network.client,
                &self.cfg,
                &self.topics.availability,
            )?;
            self.plugin_mqtt.discover(
                &self.network.client,
                &self.cfg,
                &self.topics.availability,
            )?;
            if self.cfg.camera_discovery {
                self.network.client.try_publish(
                    format!(
                        "homeassistant/switch/hexa_agent_{}_camera/config",
                        self.cfg.node
                    ),
                    "",
                    RETAINED,
                )?;
                self.network.client.try_publish(
                    format!("{}/camera/state", self.topics.base),
                    "",
                    RETAINED,
                )?;
            }
            Ok(())
        })();
        match publish {
            Ok(()) => {
                self.logs.discovery.recovered();
                self.mqtt_deadlines.discovery = None;
                self.last_report = None;
            }
            Err(error) => {
                self.logs.discovery.failure(
                    self.path,
                    format_args!("MQTT discovery failed to queue: {error:#}"),
                );
                self.mqtt_deadlines.discovery = Some(now + Duration::from_secs(5));
            }
        }
    }

    fn maintain_telemetry(&mut self, now: Instant, wall: SystemTime) {
        let report_system =
            self.cfg.exposes_metrics() && self.broker.subscribed() && !self.suspended;
        let report_session =
            self.cfg.exposes(Entity::Session) && self.broker.subscribed() && !self.suspended;
        let report_idle =
            self.cfg.exposes(Entity::UserIdle) && self.broker.subscribed() && !self.suspended;
        let report_active_window =
            self.cfg.active_window_enabled() && self.broker.subscribed() && !self.suspended;
        let report_network =
            self.cfg.exposes(Entity::Network) && self.broker.subscribed() && !self.suspended;
        let poll_media_player = self.cfg.exposes(Entity::MediaPlayer) && !self.suspended;
        self.system
            .sample_when(report_system, self.cfg.metric_interval_secs, now, &self.tx);
        self.system.poll_session(
            report_session,
            report_idle,
            self.cfg.metric_interval_secs,
            now,
            wall,
        );
        self.active_window.poll_when(
            report_active_window && !self.system.is_locked(),
            self.cfg.exposes(Entity::ActiveWindowTitle),
            now,
            &self.tx,
        );
        self.network_sensor.poll_when(report_network, now, &self.tx);
        self.playback
            .poll_session_when(poll_media_player, now, &self.tx);
        self.system.schedule_login(
            report_session && self.mqtt_deadlines.discovery.is_none(),
            now,
        );
        if self.mqtt_deadlines.discovery.is_none()
            && (report_system
                || report_session
                || report_idle
                || report_active_window
                || report_network)
        {
            let result = if report_system {
                self.system.publish_metrics(&self.network.client, &self.cfg)
            } else {
                Ok(())
            }
            .and_then(|()| {
                if report_session {
                    self.system.login(&self.network.client, now)
                } else {
                    Ok(())
                }
            })
            .and_then(|()| {
                if report_session || report_idle {
                    self.system
                        .publish_session(&self.network.client, &self.cfg, now)
                } else {
                    Ok(())
                }
            })
            .and_then(|()| {
                if report_active_window {
                    self.active_window.publish(
                        &self.network.client,
                        &self.cfg,
                        self.suspended || self.system.is_locked(),
                    )
                } else {
                    Ok(())
                }
            })
            .and_then(|()| {
                if report_network {
                    self.network_sensor.publish(&self.network.client, &self.cfg)
                } else {
                    Ok(())
                }
            });
            match result {
                Ok(()) => self.logs.system.recovered(),
                Err(error) => self.logs.system.failure(
                    self.path,
                    format_args!("MQTT system report could not queue: {error:#}"),
                ),
            }
        }
    }

    fn poll_camera(&mut self, now: Instant, check_camera: bool) {
        if self.suspended || (!check_camera && !is_due(self.camera_next, now)) {
            return;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let retry_watch = self
                .camera_watch
                .as_ref()
                .is_some_and(|watch| !watch.is_complete() && is_due(self.camera_next, now));
            if retry_watch {
                self.camera_watch = None;
            } else if let Some(watch) = self.camera_watch.as_mut()
                && let Err(error) = watch.refresh()
            {
                self.logs.camera.failure(
                    self.path,
                    format_args!("Camera events unavailable: {error:#}"),
                );
                self.camera_watch = None;
            }
            if self.camera_watch.is_none() {
                self.camera_watch = match camera::Watch::new(self.tx.clone()) {
                    Ok(watch) => {
                        self.logs.camera.recovered();
                        Some(watch)
                    }
                    Err(error) => {
                        self.logs.camera.failure(
                            self.path,
                            format_args!("Camera events unavailable: {error:#}"),
                        );
                        None
                    }
                };
            }
        }
        self.camera = (self.read_camera)();
        #[cfg(target_os = "linux")]
        {
            self.camera_next = Some(Instant::now() + LINUX_CAMERA_POLL);
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.camera_next = if self
                .camera_watch
                .as_ref()
                .is_none_or(|watch| !watch.is_complete())
            {
                Some(
                    self.camera_next
                        .filter(|at| *at > now)
                        .unwrap_or_else(|| Instant::now() + CAMERA_WATCH_RETRY),
                )
            } else {
                None
            };
        }
    }

    fn update_audio(
        &mut self,
        now: Instant,
        wall: SystemTime,
        protection: Protection,
        override_allowed: bool,
        turn: &Turn,
    ) {
        let backstop = self
            .audio_events
            .backstop_interval(self.protected, self.privacy.locked())
            .filter(|_| !self.suspended);
        if turn.read_audio && (!self.suspended || matches!(turn.local, Some(Command::Mute))) {
            let policy = protection;
            let devices = self.audio.inputs().or_else(|error| {
                if matches!(turn.local, Some(Command::Mute)) {
                    self.door.pending_enable = None;
                    self.privacy
                        .tick_microphone(&audio::Inputs::default(), Some(false), false)?;
                }
                Err(error)
            });
            let result = devices.and_then(|devices| {
                let action = match turn.local {
                    Some(Command::Mute) => Some(false),
                    Some(Command::Unmute) => Some(true),
                    Some(Command::Toggle) => toggle_target(
                        Privacy::observe(&devices).unwrap_or(MicState::Error),
                        self.privacy.locked() && !override_allowed,
                    ),
                    _ => None,
                };
                let reading = match action {
                    Some(false) => {
                        self.door.pending_enable = None;
                        self.privacy
                            .tick_microphone(&devices, Some(false), policy.allows_restore())
                    }
                    Some(true)
                        if policy.allows_manual_control()
                            || (turn.enable_authorized && policy.allows_restore()) =>
                    {
                        self.privacy.tick_microphone(&devices, Some(true), true)
                    }
                    Some(true) if policy == Protection::Released || override_allowed => {
                        self.door.request_enable(&self.ha, &self.tx);
                        self.privacy.tick_microphone(&devices, None, false)
                    }
                    Some(true) => {
                        log(
                            self.path,
                            "Unmute ignored: waiting for door protection to release",
                        );
                        self.privacy.tick_microphone(&devices, None, false)
                    }
                    None => self
                        .privacy
                        .tick_microphone(&devices, None, policy.allows_restore()),
                }?;
                Ok((reading.state, reading.capture_active, devices.capture()))
            });

            let end = Instant::now();
            let fallback = backstop.map(|interval| end + interval);
            match result {
                Ok(reading) => {
                    self.observation = reading;
                    self.logs.audio.recovered();
                    self.audio_retry = Duration::from_secs(1);
                    self.next_audio = fallback;
                }
                Err(error) => {
                    self.observation = (MicState::Error, false, audio::Capture::default());
                    self.logs
                        .audio
                        .failure(self.path, format_args!("Audio: {error:#}"));
                    let retry = if self.privacy.locked() {
                        Duration::from_millis(250)
                    } else {
                        self.audio_retry
                    };
                    self.audio_retry = (self.audio_retry * 2).min(Duration::from_secs(30));
                    self.next_audio = Some(fallback.map_or(end + retry, |at| at.min(end + retry)));
                }
            }
        } else if self.suspended {
            self.next_audio = None;
        }

        if let Some(interval) = backstop {
            self.fallback_clock = Some((now, wall));
            if self.next_audio.is_none() {
                self.next_audio = Some(Instant::now() + interval);
            }
        } else {
            self.fallback_clock = None;
            if self.observation.0 != MicState::Error {
                self.next_audio = None;
            }
        }
    }

    fn publish_state(&mut self, now: Instant) {
        let (mic, _, capture) = &self.observation;
        let report = MqttReport {
            microphone: self
                .cfg
                .exposes(Entity::Microphone)
                .then(|| mic.ha_enabled())
                .flatten(),
            speaker: ((self.cfg.exposes(Entity::SpeakerMute)
                || self.cfg.exposes(Entity::SpeakerVolume))
                && self.playback.subscribed)
                .then_some(self.playback.output),
            media_player: (self.cfg.exposes(Entity::MediaPlayer) && self.playback.subscribed).then(
                || {
                    if self.suspended {
                        (playback::MediaSession::idle(), audio::Output::default())
                    } else {
                        let session = self
                            .local_player
                            .session_override()
                            .unwrap_or_else(|| self.playback.session.clone());
                        (session, self.playback.output)
                    }
                },
            ),
            usage: std::array::from_fn(|i| {
                self.cfg.exposes(self.usage[i].entity).then(|| {
                    if self.suspended {
                        audio::Capture::default()
                    } else if self.usage[i].entity == Entity::MicrophoneUse {
                        capture.clone()
                    } else {
                        self.camera.clone()
                    }
                })
            }),
        };
        if !self.broker.subscribed()
            || self.mqtt_deadlines.discovery.is_some()
            || self.last_report.as_ref() == Some(&report)
        {
            self.mqtt_deadlines.publish_state = None;
        } else if self.mqtt_deadlines.publish_state.is_none()
            || is_due(self.mqtt_deadlines.publish_state, now)
        {
            let publish = (|| -> Result<()> {
                if self
                    .last_report
                    .as_ref()
                    .is_none_or(|last| last.microphone != report.microphone)
                {
                    self.network.client.try_publish(
                        &self.topics.state,
                        match report.microphone {
                            Some(true) => "ON",
                            Some(false) => "OFF",
                            None => "",
                        },
                        RETAINED,
                    )?;
                }
                if report.speaker.is_some()
                    && self
                        .last_report
                        .as_ref()
                        .is_none_or(|last| last.speaker != report.speaker)
                {
                    self.playback.publish(&self.network.client, &self.cfg)?;
                }
                if let Some((session, output)) = &report.media_player
                    && self
                        .last_report
                        .as_ref()
                        .is_none_or(|last| last.media_player != report.media_player)
                {
                    self.playback
                        .publish_media_player(&self.network.client, session, *output)?;
                }
                for (index, sensor) in self.usage.iter().enumerate() {
                    if let Some(capture) = &report.usage[index]
                        && self
                            .last_report
                            .as_ref()
                            .is_none_or(|last| last.usage[index] != report.usage[index])
                    {
                        sensor.publish(&self.network.client, capture)?;
                    }
                }
                if self.last_report.is_none() {
                    self.network.client.try_publish(
                        &self.topics.availability,
                        "online",
                        RETAINED,
                    )?;
                }
                Ok(())
            })();
            match publish {
                Ok(()) => {
                    self.logs.state.recovered();
                    self.last_report = Some(report);
                    self.mqtt_deadlines.publish_state = None;
                }
                Err(error) => {
                    self.logs.state.failure(
                        self.path,
                        format_args!("MQTT state failed to queue: {error:#}"),
                    );
                    self.mqtt_deadlines.publish_state = Some(now + Duration::from_secs(5));
                }
            }
        }
    }

    fn handle_local_media_action(&self, action: playback::Media) -> bool {
        match action {
            playback::Media::Play => self.local_player.play(None).unwrap_or(false),
            playback::Media::Pause => self.local_player.pause(Some(true)),
            playback::Media::Stop => self.local_player.stop(),
            playback::Media::PlayPause => self.local_player.pause(None),
            playback::Media::Next => self.local_player.next(),
            playback::Media::Previous => self.local_player.previous(),
        }
    }

    fn maintain_mpd(&mut self, now: Instant) {
        self.local_player.set_ha(&self.ha);
        let enabled = self.cfg.exposes(Entity::MediaPlayer);
        let active = enabled && !self.suspended;
        if active {
            match ensure_mpd_password(&mut self.cfg, self.path) {
                Ok(true) => self.logs.mpd.recovered(),
                Ok(false) => {
                    self.mpd_server = None;
                    self.local_player.clear();
                    self.logs.mpd.failure(
                        self.path,
                        format_args!(
                            "MPD media player paused while OS keychain is locked; unlock keychain to restore the saved password"
                        ),
                    );
                    return;
                }
                Err(error) => {
                    self.logs.mpd.failure(
                        self.path,
                        format_args!("Could not generate MPD password: {error:#}"),
                    );
                    return;
                }
            }
            if self.ha.configured() {
                if self.mpd_bind_sync.should_run(&self.ha.url, now) {
                    let generation = self.mpd_bind_sync.start();
                    let ha = self.ha.clone();
                    let ha_url = ha.url.clone();
                    let tx = self.tx.clone();
                    if std::thread::Builder::new()
                        .name("ha-mpd-ip".into())
                        .spawn(move || {
                            let result = crate::home_assistant::mpd::local_ip_for(&ha);
                            let _ = tx.send(Message::MpdBindResolved(generation, ha_url, result));
                        })
                        .is_err()
                    {
                        self.mpd_bind_sync
                            .finish(generation, self.ha.url.clone(), false, now);
                    }
                }
                if self.mpd_bind_ip.is_none() {
                    return;
                }
            } else {
                self.mpd_bind_ip = None;
            }
            if let Ok(mut guard) = self.mpd_state.write() {
                guard.session = self.playback.session.clone();
                guard.output = self.playback.output;
            }
            let bind_ip = self.mpd_bind_ip;
            let listener_bind_ip = match bind_ip {
                Some(std::net::IpAddr::V6(_)) => {
                    Some(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED))
                }
                _ => None,
            };
            let port = self.cfg.mpd_port;
            let password = self.cfg.mpd_password.clone();
            if self
                .mpd_server
                .as_ref()
                .is_none_or(|server| !server.matches(listener_bind_ip, port, &password))
            {
                self.mpd_server = None;
                if self.mpd_server_retry_at.is_none_or(|at| now >= at) {
                    match mpd::MpdServer::start(
                        listener_bind_ip,
                        port,
                        password,
                        Arc::clone(&self.mpd_state),
                        self.local_player.clone(),
                        self.tx.clone(),
                    ) {
                        Ok(server) => {
                            self.mpd_server = Some(server);
                            self.mpd_server_retry_at = None;
                            self.mpd_server_backoff_secs = 5;
                            self.logs.mpd.recovered();
                        }
                        Err(error) => {
                            self.logs.mpd.failure(
                                self.path,
                                format_args!("MPD media player server: {error:#}"),
                            );
                            self.mpd_server_retry_at =
                                Some(now + Duration::from_secs(self.mpd_server_backoff_secs));
                            self.mpd_server_backoff_secs =
                                (self.mpd_server_backoff_secs * 2).min(60);
                        }
                    }
                }
            }
        } else {
            self.mpd_server = None;
            self.mpd_server_retry_at = None;
            self.mpd_server_backoff_secs = 5;
            self.local_player.clear();
        }

        if self.suspended || !self.ha.configured() {
            return;
        }
        if enabled && self.mpd_server.is_none() {
            return;
        }
        let target: MpdSyncKey = (
            enabled,
            enabled.then_some(self.mpd_bind_ip).flatten(),
            self.cfg.mpd_port,
            self.ha.url.clone(),
            self.cfg.mpd_password.clone(),
        );
        if !self.mpd_ha_sync.should_run(&target, now) {
            return;
        }
        let generation = self.mpd_ha_sync.start();
        let path = self.path.to_owned();
        let ha = self.ha.clone();
        let node = self.cfg.node.clone();
        let port = self.cfg.mpd_port;
        let password = self.cfg.mpd_password.clone();
        let advertised_ip = enabled.then_some(self.mpd_bind_ip).flatten();
        let tx = self.tx.clone();
        if std::thread::Builder::new()
            .name("ha-mpd-sync".into())
            .spawn(move || {
                let result = crate::home_assistant::mpd::sync(
                    &path,
                    &ha,
                    &node,
                    enabled,
                    port,
                    &password,
                    advertised_ip,
                );
                let _ = tx.send(Message::MpdSyncResult(generation, target, result));
            })
            .is_err()
        {
            self.mpd_ha_sync.finish(
                generation,
                (
                    enabled,
                    enabled.then_some(self.mpd_bind_ip).flatten(),
                    self.cfg.mpd_port,
                    self.ha.url.clone(),
                    self.cfg.mpd_password.clone(),
                ),
                false,
                now,
            );
        }
    }

    fn maintain_notify_script(&mut self, now: Instant) {
        if self.suspended || !self.ha.configured() {
            return;
        }
        let enabled = InboundNotify::enabled(&self.cfg) && !self.cfg.host.is_empty();
        let target: NotifyScriptSyncKey = (enabled, self.ha.url.clone(), self.cfg.node.clone());
        if !self.notify_script_sync.should_run(&target, now) {
            return;
        }
        let generation = self.notify_script_sync.start();
        let path = self.path.to_owned();
        let ha = self.ha.clone();
        let node = self.cfg.node.clone();
        let tx = self.tx.clone();
        if std::thread::Builder::new()
            .name("ha-notify-script-sync".into())
            .spawn(move || {
                let result = crate::home_assistant::notify_script::sync(&path, &ha, &node, enabled);
                let _ = tx.send(Message::NotifyScriptSyncResult(generation, target, result));
            })
            .is_err()
        {
            self.notify_script_sync.finish(
                generation,
                (enabled, self.ha.url.clone(), self.cfg.node.clone()),
                false,
                now,
            );
        }
    }

    fn shutdown(mut self, rx: &mpsc::Receiver<Message>) -> Result<()> {
        let was_subscribed = self.broker.subscribed();
        self.mpd_server = None;
        self.local_player.shutdown();
        drop(self.audio_events);
        self.network.stop();
        if was_subscribed {
            let deadline = Instant::now() + Duration::from_secs(1);
            while !self.network.finished() && Instant::now() < deadline {
                match wait_for_event(rx, Some(deadline)) {
                    Ok(Message::NetworkStopped(g)) if g == self.network.generation() => {
                        self.network
                            .join()
                            .map_err(|_| anyhow::anyhow!("MQTT worker panicked"))?;
                    }
                    Err(_) => break,
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    path: &Path,
    rx: mpsc::Receiver<Message>,
    tx: mpsc::Sender<Message>,
    mut update: impl FnMut(Status),
    mut switch_focus: impl FnMut(DoorFocus),
    mut notify: impl FnMut(InboundNotification),
    mut on_remote_action: impl FnMut(RemoteActionEvent),
    mut on_plugin_ha_command: impl FnMut(crate::plugins::protocol::PluginId, String, String),
) -> Result<()> {
    let mut agent = Agent::new(path, tx)?;
    loop {
        agent.restart_network_if_ready()?;
        let event = wait_for_event(&rx, agent.next_deadline());
        let now = Instant::now();
        let wall = SystemTime::now();
        if agent.step(
            event,
            now,
            wall,
            &mut update,
            &mut switch_focus,
            &mut notify,
            &mut on_remote_action,
            &mut on_plugin_ha_command,
        )? {
            return agent.shutdown(&rx);
        }
    }
}

fn is_due(deadline: Option<Instant>, now: Instant) -> bool {
    deadline.is_some_and(|at| now >= at)
}
fn ensure_mpd_password(cfg: &mut Config, path: &Path) -> Result<bool> {
    if !cfg.mpd_password.is_empty() {
        return Ok(true);
    }
    if cfg.mpd_password_locked {
        return Ok(false);
    }
    let password = mpd::generate_password()?;
    cfg.mpd_password = password;
    if let Err(error) = Config::save_mpd_password(path, &cfg.mpd_password) {
        log(
            path,
            &format!("Could not persist generated MPD password: {error:#}"),
        );
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn protection_policy_permissions() {
        assert!(Protection::Manual.allows_restore());
        assert!(Protection::Manual.allows_manual_control());
        assert!(!Protection::Unconfirmed.allows_restore());
        assert!(Protection::Unconfirmed.allows_manual_control());
        assert!(!Protection::Locked.allows_restore());
        assert!(!Protection::Locked.allows_manual_control());
        assert!(Protection::Released.allows_restore());
        assert!(!Protection::Released.allows_manual_control());
    }

    #[test]
    fn door_only_delays_release_after_observed_open() {
        let now = Instant::now();
        let mut door = Door::new();
        assert!(!door.allows_restore());
        // Unknown -> Closed restores immediately without a 3s delay.
        assert!(!door.observe(DoorState::Closed, now));
        assert_eq!(door.release_at, None);
        assert!(door.allows_restore());
        // Closed -> Open -> Closed arms the 3s release delay.
        assert!(door.observe(DoorState::Open, now));
        assert_eq!(door.release_at, None);
        assert!(!door.allows_restore());
        assert!(!door.observe(DoorState::Closed, now));
        assert_eq!(door.release_at, Some(now + Duration::from_secs(3)));
        door.observe(DoorState::Closed, now + Duration::from_secs(1));
        assert_eq!(door.release_at, Some(now + Duration::from_secs(3)));
        assert!(!door.allows_restore());
        // Temporary override clears the 3s delay when the door later closes.
        assert!(door.observe(DoorState::Open, now));
        door.mic_released = true;
        assert!(!door.observe(DoorState::Open, now));
        assert!(door.mic_released);
        door.observe(DoorState::Closed, now);
        assert!(!door.mic_released);
        assert!(door.allows_restore());
        door.observe(DoorState::Unknown, now);
        assert!(!door.allows_restore());
        assert!(!door.observe(DoorState::Open, now));
    }

    #[test]
    fn local_mic_release_is_limited_to_the_current_open_door() -> Result<()> {
        let path = std::env::temp_dir().join(format!("hexaagent-release-{}", std::process::id()));
        let mut privacy = Privacy::load(&path)?;
        let mut door = Door::new();
        let now = Instant::now();
        door.observe(DoorState::Open, now);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Locked
        );
        door.pending_enable = Some(9);
        assert_eq!(
            door.finish_enable(0, 9, DoorState::Open, false),
            Some(false)
        );
        assert!(!door.mic_released);
        door.pending_enable = Some(10);
        assert_eq!(door.finish_enable(0, 10, DoorState::Open, true), Some(true));
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Manual
        );
        assert!(!privacy.locked());

        door.pending_enable = Some(11);
        door.revoke_override();
        assert_eq!(door.finish_enable(0, 11, DoorState::Open, false), None);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Locked
        );

        let mut status = Status {
            mic: MicState::Muted,
            locked: true,
            door_open: true,
            fresh: true,
            ..Status::default()
        };
        assert!(!status.can_unmute());
        status.allow_mic_override = true;
        assert!(status.can_unmute());
        status.fresh = false;
        assert!(!status.can_unmute());

        door.pending_enable = Some(12);
        assert_eq!(door.finish_enable(0, 12, DoorState::Open, true), Some(true));
        door.observe(DoorState::Closed, now);
        assert!(!door.mic_released);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Released
        );
        door.observe(DoorState::Open, now);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Locked
        );

        door.mic_released = true;
        door.observe(DoorState::Unknown, now);
        assert!(!door.mic_released);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Unconfirmed
        );
        assert!(!privacy.locked());
        Ok(())
    }

    #[test]
    fn unknown_offline_and_suspend_never_lock_and_closed_restores() -> Result<()> {
        let path = std::env::temp_dir().join(format!("hexaagent-offline-{}", std::process::id()));
        let mut privacy = Privacy::load(&path)?;
        let now = Instant::now();
        let mut door = Door::new();
        door.observe(DoorState::Open, now);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Locked
        );
        door.pending_enable = Some(12);

        door.observe(DoorState::Offline, now);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Unconfirmed
        );
        assert!(!privacy.locked());
        assert_eq!(door.finish_enable(0, 12, DoorState::Closed, false), None);
        let status = Status {
            mic: MicState::Muted,
            ha_offline: true,
            ..Status::default()
        };
        assert!(status.can_unmute());

        // Unknown never locks, and Unknown -> Closed releases immediately.
        door.ha = HaStatus::Connected;
        door.observe(DoorState::Unknown, now);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Unconfirmed
        );
        assert!(!privacy.locked());
        door.observe(DoorState::Closed, now);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Released
        );
        assert!(!privacy.locked());

        // Suspend never locks either.
        assert_eq!(
            door.apply_privacy(&mut privacy, true, true),
            Protection::Unconfirmed
        );
        assert!(!privacy.locked());
        Ok(())
    }

    #[test]
    fn startup_reconnect_and_suspend_never_lock_without_confirmed_open() -> Result<()> {
        let path = std::env::temp_dir().join(format!("hexaagent-no-flap-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        let mut privacy = Privacy::load(&path)?;
        let now = Instant::now();
        let mut door = Door::new();
        door.ha = HaStatus::Connecting;

        // Startup while HA is connecting must not lock even if a stale lock was persisted.
        privacy.set_lock(true);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Unconfirmed
        );
        assert!(!privacy.locked());

        // Initial closed event releases immediately without a 3s lock flap.
        door.ha = HaStatus::Connected;
        door.observe(DoorState::Closed, now);
        assert!(door.release_at.is_none());
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Released
        );
        assert!(!privacy.locked());

        // Offline -> Closed reconnect must not lock or impose a 3s delay.
        door.ha = HaStatus::Offline;
        door.observe(DoorState::Offline, now);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Unconfirmed
        );
        door.ha = HaStatus::Connected;
        door.observe(DoorState::Closed, now);
        assert!(door.release_at.is_none());
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Released
        );
        assert!(!privacy.locked());

        // Confirmed Open -> Closed still honors the 3s release delay.
        door.observe(DoorState::Open, now);
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Locked
        );
        assert!(privacy.locked());
        door.observe(DoorState::Closed, now);
        assert!(door.release_at.is_some());
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Locked
        );
        assert!(privacy.locked());
        door.release_at = None;
        assert_eq!(
            door.apply_privacy(&mut privacy, true, false),
            Protection::Released
        );
        assert!(!privacy.locked());
        let _ = fs::remove_file(&path);
        Ok(())
    }

    #[test]
    fn protected_unmute_requires_the_current_request_and_door_state() {
        let mut door = Door::new();
        door.state = DoorState::Closed;
        door.pending_enable = Some(10);
        assert_eq!(door.finish_enable(1, 10, DoorState::Closed, false), None);
        assert_eq!(door.finish_enable(0, 9, DoorState::Closed, false), None);
        assert_eq!(
            door.finish_enable(0, 10, DoorState::Open, false),
            Some(false)
        );
        door.pending_enable = Some(11);
        assert_eq!(
            door.finish_enable(0, 11, DoorState::Closed, false),
            Some(true)
        );
        assert_eq!(door.finish_enable(0, 11, DoorState::Closed, false), None);
        door.pending_enable = Some(12);
        door.observe(DoorState::Open, Instant::now());
        assert_eq!(door.finish_enable(0, 12, DoorState::Closed, false), None);
    }

    #[test]
    fn only_pending_mqtt_work_arms_a_deadline() {
        let now = Instant::now();
        let mut broker = Broker::online();
        let mut deadlines = MqttDeadlines {
            subscribe: now,
            discovery: None,
            publish_state: None,
        };
        assert_eq!(deadlines.next(broker), Some(now));
        broker.set_subscriptions(Subscriptions::Active);
        assert_eq!(deadlines.next(broker), None);
        deadlines.publish_state = Some(now);
        assert_eq!(deadlines.next(broker), Some(now));
        assert_eq!(
            deadlines.next(Broker::Offline(MqttStatus::Unreachable)),
            None
        );
    }

    #[test]
    fn toggle_never_enables_mixed_or_locked() {
        use MicState::*;
        for state in [Enabled, Mixed, Error] {
            assert_eq!(toggle_target(state, false), Some(false));
        }
        assert_eq!(toggle_target(Muted, false), Some(true));
        assert_eq!(toggle_target(Unknown, false), None);
        for state in [Enabled, Muted, Mixed, Error, Unknown] {
            assert_eq!(toggle_target(state, true), None);
        }
    }

    #[test]
    fn subscriptions_require_the_matching_ack_and_all_granted_topics() {
        let pending = Subscriptions::Sent(3);
        let grants = [SubscribeReasonCode::Success(Q); 3];
        assert_eq!(pending.acknowledge(1, &grants, 3), pending);
        assert_eq!(pending.acknowledge(3, &grants, 3), Subscriptions::Active);
        assert_eq!(
            pending.acknowledge(3, &grants[..2], 2),
            Subscriptions::Active
        );
        let mut denied = grants;
        denied[1] = SubscribeReasonCode::Failure;
        assert_eq!(pending.acknowledge(3, &denied, 3), Subscriptions::Rejected);
        assert_eq!(
            pending.acknowledge(3, &grants[..2], 3),
            Subscriptions::Rejected
        );
    }

    #[test]
    fn invalid_saved_state_is_preserved_for_operator_recovery() -> Result<()> {
        let folder =
            std::env::temp_dir().join(format!("hexa-agent-recovery-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let result = (|| -> Result<()> {
            let state = folder.join("state.json");
            fs::write(&state, b"incomplete snapshot")?;
            let (tx, rx) = mpsc::channel();
            let error = run(
                &folder.join("config.toml"),
                rx,
                tx,
                |_| {},
                |_| {},
                |_| {},
                |_| {},
                |_, _, _| {},
            )
            .unwrap_err();
            assert!(error.is::<StartupStateError>());
            assert_eq!(fs::read(state)?, b"incomplete snapshot");
            Ok(())
        })();
        fs::remove_dir_all(folder)?;
        result
    }

    #[test]
    fn upgrade_handoff_exits_cleanly_while_preserving_locked_state() -> Result<()> {
        let folder = std::env::temp_dir().join(format!(
            "hexa-agent-handoff-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&folder)?;
        let result = (|| -> Result<()> {
            let state = folder.join("state.json");
            let initial_state = br#"{"locked":true,"manual_mute":false,"original":{},"manual":{}}"#;
            fs::write(&state, initial_state)?;
            let (tx, rx) = mpsc::channel();
            tx.send(Message::Local(Command::UpgradeHandoff))?;
            run(
                &folder.join("config.toml"),
                rx,
                tx,
                |_| {},
                |_| {},
                |_| {},
                |_| {},
                |_, _, _| {},
            )?;
            let after: serde_json::Value = serde_json::from_slice(&fs::read(&state)?)?;
            assert_eq!(after["locked"], true);
            Ok(())
        })();
        let _ = fs::remove_dir_all(folder);
        result
    }

    #[test]
    fn home_assistant_outage_preserves_door_snapshot_for_reconnect_and_manual_override()
    -> Result<()> {
        use crate::audio::{Control, Input, Inputs, Snapshot};
        use std::{cell::RefCell, rc::Rc};

        struct FakeInput {
            id: String,
            state: Rc<RefCell<Snapshot>>,
        }
        impl Input for FakeInput {
            fn id(&self) -> &str {
                &self.id
            }
            fn read(&self) -> Result<Snapshot> {
                Ok(self.state.borrow().clone())
            }
            fn write(&self, control: &Control) -> Result<()> {
                self.state.borrow_mut()[0] = control.clone();
                Ok(())
            }
            fn capture_clients(&self) -> Option<&[Option<String>]> {
                Some(&[])
            }
        }

        let make_inputs = |gain: f32| {
            let state = Rc::new(RefCell::new(vec![Control {
                selector: 1,
                element: 0,
                value: gain,
                mute_flag: false,
            }]));
            let mut inputs = Inputs::default();
            inputs.add(Ok(Some(FakeInput {
                id: "mic".into(),
                state: state.clone(),
            })));
            (inputs, state)
        };
        let tick = |door: &Door,
                    privacy: &mut Privacy,
                    inputs: &Inputs,
                    protected: bool,
                    cmd: Option<bool>|
         -> Result<(Protection, MicState)> {
            let policy = door.apply_privacy(privacy, protected, false);
            let reading = match cmd {
                Some(false) => {
                    privacy.tick_microphone(inputs, Some(false), policy.allows_restore())?
                }
                Some(true) if policy.allows_manual_control() => {
                    privacy.tick_microphone(inputs, Some(true), true)?
                }
                _ => privacy.tick_microphone(inputs, None, policy.allows_restore())?,
            };
            Ok((policy, reading.state))
        };

        let folder = std::env::temp_dir().join(format!(
            "hexaagent-offline-restore-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&folder)?;
        let result = (|| -> Result<()> {
            let now = Instant::now();

            // 1. Open -> Offline -> Closed restores the pre-mute gain automatically.
            let mut privacy = Privacy::load(&folder.join("case1.json"))?;
            let (inputs, state) = make_inputs(0.6);
            let mut door = Door::new();
            door.ha = HaStatus::Connected;
            door.observe(DoorState::Open, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Locked, MicState::Muted)
            );

            door.ha = HaStatus::Offline;
            door.observe(DoorState::Offline, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Unconfirmed, MicState::Muted)
            );
            assert!(!privacy.locked());

            door.ha = HaStatus::Connected;
            door.observe(DoorState::Closed, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Released, MicState::Enabled)
            );
            assert_eq!(state.borrow()[0].value, 0.6);

            // 2. Open -> Offline -> Open -> Closed keeps the original unmuted snapshot (never overwrites with muted).
            let mut privacy = Privacy::load(&folder.join("case2.json"))?;
            let (inputs, state) = make_inputs(0.5);
            let mut door = Door::new();
            door.ha = HaStatus::Connected;
            door.observe(DoorState::Open, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Locked, MicState::Muted)
            );

            door.ha = HaStatus::Offline;
            door.observe(DoorState::Offline, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Unconfirmed, MicState::Muted)
            );

            door.ha = HaStatus::Connected;
            door.observe(DoorState::Open, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Locked, MicState::Muted)
            );

            door.observe(DoorState::Closed, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Locked, MicState::Muted)
            );
            door.release_at = None;
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Released, MicState::Enabled)
            );
            assert_eq!(state.borrow()[0].value, 0.5);

            // 3. Open -> Closed (3s cooldown) -> Offline -> Closed restores once HA returns.
            let mut privacy = Privacy::load(&folder.join("case3.json"))?;
            let (inputs, state) = make_inputs(0.7);
            let mut door = Door::new();
            door.ha = HaStatus::Connected;
            door.observe(DoorState::Open, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Locked, MicState::Muted)
            );
            door.observe(DoorState::Closed, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Locked, MicState::Muted)
            );
            door.ha = HaStatus::Offline;
            door.observe(DoorState::Offline, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Unconfirmed, MicState::Muted)
            );
            door.ha = HaStatus::Connected;
            door.observe(DoorState::Closed, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Released, MicState::Enabled)
            );
            assert_eq!(state.borrow()[0].value, 0.7);

            // 4. Explicit manual unmute while HA is offline still works immediately and restores saved gain.
            let mut privacy = Privacy::load(&folder.join("case4.json"))?;
            let (inputs, state) = make_inputs(0.45);
            let mut door = Door::new();
            door.ha = HaStatus::Connected;
            door.observe(DoorState::Open, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Locked, MicState::Muted)
            );
            door.ha = HaStatus::Offline;
            door.observe(DoorState::Offline, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Unconfirmed, MicState::Muted)
            );
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, Some(true))?,
                (Protection::Unconfirmed, MicState::Enabled)
            );
            assert_eq!(state.borrow()[0].value, 0.45);

            // 5. Explicit manual mute while HA is offline supersedes automatic restore on reconnect.
            let mut privacy = Privacy::load(&folder.join("case5.json"))?;
            let (inputs, state) = make_inputs(0.55);
            let mut door = Door::new();
            door.ha = HaStatus::Connected;
            door.observe(DoorState::Open, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Locked, MicState::Muted)
            );
            door.ha = HaStatus::Offline;
            door.observe(DoorState::Offline, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, Some(false))?,
                (Protection::Unconfirmed, MicState::Muted)
            );
            door.ha = HaStatus::Connected;
            door.observe(DoorState::Closed, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Released, MicState::Muted)
            );
            assert_eq!(
                privacy.tick_microphone(&inputs, Some(true), true)?.state,
                MicState::Enabled
            );
            assert_eq!(state.borrow()[0].value, 0.55);

            // 6. Enabled mic stays enabled when door becomes Unknown; Open -> Unknown stays muted until Closed.
            let mut privacy = Privacy::load(&folder.join("case6.json"))?;
            let (inputs, state) = make_inputs(0.65);
            let mut door = Door::new();
            door.ha = HaStatus::Connected;
            door.observe(DoorState::Closed, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Released, MicState::Enabled)
            );
            door.observe(DoorState::Unknown, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Unconfirmed, MicState::Enabled)
            );
            door.observe(DoorState::Open, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Locked, MicState::Muted)
            );
            door.observe(DoorState::Unknown, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Unconfirmed, MicState::Muted)
            );
            door.observe(DoorState::Closed, now);
            assert_eq!(
                tick(&door, &mut privacy, &inputs, true, None)?,
                (Protection::Released, MicState::Enabled)
            );
            assert_eq!(state.borrow()[0].value, 0.65);

            Ok(())
        })();
        let _ = fs::remove_dir_all(folder);
        result
    }

    #[test]
    fn locked_keychain_does_not_rotate_or_persist_mpd_password() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "hexaagent-mpd-locked-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("config.toml");
        let mut cfg = Config {
            mpd_password: String::new(),
            mpd_password_locked: true,
            ..Config::default()
        };
        let ready = ensure_mpd_password(&mut cfg, &path)?;
        assert!(!ready);
        assert!(cfg.mpd_password.is_empty());
        assert!(cfg.mpd_password_locked);
        assert!(!path.exists());
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn ha_sync_state_backs_off_on_failure_and_resets_on_invalidate() {
        let mut sync = HaSyncState::<u32>::new();
        let t0 = Instant::now();
        assert!(sync.should_run(&1, t0));
        let g0 = sync.start();
        assert!(!sync.should_run(&1, t0));

        // Failure schedules 15s backoff and doubles on consecutive failures.
        assert!(sync.finish(g0, 1, false, t0));
        assert!(!sync.should_run(&1, t0 + Duration::from_secs(14)));
        assert!(sync.should_run(&1, t0 + Duration::from_secs(15)));

        let g1 = sync.start();
        assert!(sync.finish(g1, 1, false, t0 + Duration::from_secs(15)));
        assert!(!sync.should_run(&1, t0 + Duration::from_secs(44)));
        assert!(sync.should_run(&1, t0 + Duration::from_secs(45)));

        // Success deduplicates matching key until key changes or invalidated.
        let g2 = sync.start();
        assert!(sync.finish(g2, 1, true, t0 + Duration::from_secs(45)));
        assert!(!sync.should_run(&1, t0 + Duration::from_secs(45)));
        assert!(sync.should_run(&2, t0 + Duration::from_secs(45)));

        sync.invalidate();
        assert!(sync.should_run(&1, t0 + Duration::from_secs(45)));

        // Invalidation while in flight keeps serialization, then ignores stale completion so key re-runs.
        let stale_gen = sync.start();
        sync.invalidate();
        assert!(!sync.should_run(&1, t0 + Duration::from_secs(45)));
        assert!(!sync.finish(stale_gen, 1, true, t0 + Duration::from_secs(46)));
        assert!(sync.should_run(&1, t0 + Duration::from_secs(46)));
    }
}
