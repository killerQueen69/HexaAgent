use super::{Message, RETAINED, apply_category, mqtt_device, mqtt_origin};
use crate::{
    audio::{Output, OutputCommand},
    logging::log,
    mqtt_config::{Config, Entity},
};
use anyhow::{Context, Result};
use rumqttc::{Client, PublishOptions, QoS};
use serde::Serialize;
use serde_json::json;
use std::{
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

const MEDIA_POLL_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Media {
    Play,
    Pause,
    Stop,
    PlayPause,
    Previous,
    Next,
}

impl Media {
    fn payload(self) -> &'static str {
        match self {
            Self::Play => "PLAY",
            Self::Pause => "PAUSE",
            Self::Stop => "STOP",
            Self::PlayPause => "PLAY_PAUSE",
            Self::Previous => "PREVIOUS",
            Self::Next => "NEXT",
        }
    }

    pub(super) fn allowed(self, cfg: &Config) -> bool {
        if cfg.exposes(Entity::MediaPlayer) {
            return true;
        }
        match self {
            Self::PlayPause => cfg.exposes(Entity::PlayPause),
            Self::Previous => cfg.exposes(Entity::PreviousTrack),
            Self::Next => cfg.exposes(Entity::NextTrack),
            Self::Play | Self::Pause | Self::Stop => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Action {
    Output(OutputCommand),
    Media(Media),
}

pub(super) fn parse(payload: &[u8]) -> Option<Action> {
    let payload = std::str::from_utf8(payload).ok()?;
    let action = match payload {
        "PLAY" => Action::Media(Media::Play),
        "PAUSE" => Action::Media(Media::Pause),
        "STOP" => Action::Media(Media::Stop),
        "PLAY_PAUSE" => Action::Media(Media::PlayPause),
        "PREVIOUS" => Action::Media(Media::Previous),
        "NEXT" => Action::Media(Media::Next),
        "MUTE ON" => Action::Output(OutputCommand::Mute(true)),
        "MUTE OFF" => Action::Output(OutputCommand::Mute(false)),
        _ => {
            let percent: f32 = payload.strip_prefix("VOLUME ")?.parse().ok()?;
            if !(0.0..=100.0).contains(&percent) {
                return None;
            }
            Action::Output(OutputCommand::Volume(percent / 100.0))
        }
    };
    Some(action)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct MediaSession {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
}

impl Default for MediaSession {
    fn default() -> Self {
        Self::idle()
    }
}

impl MediaSession {
    pub(crate) fn idle() -> Self {
        Self {
            state: "idle",
            title: None,
            artist: None,
            album: None,
            app: None,
            duration: None,
            position: None,
            artwork_url: None,
        }
    }
}

pub(super) struct Playback {
    pub command_topic: String,
    pub subscribed: bool,
    pub output: Output,
    pub session: MediaSession,
    state_topic: String,
    result_topic: String,
    media_state_topic: String,
    busy: bool,
    poll_worker: Option<mpsc::SyncSender<()>>,
    poll_at: Option<Instant>,
}

impl Playback {
    pub(super) fn new(base: &str) -> Self {
        Self {
            command_topic: format!("{base}/playback/set"),
            subscribed: false,
            output: Output::default(),
            session: MediaSession::idle(),
            state_topic: format!("{base}/playback/state"),
            result_topic: format!("{base}/playback/result"),
            media_state_topic: format!("{base}/media_player/state"),
            busy: false,
            poll_worker: None,
            poll_at: None,
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.poll_at
    }

    pub(super) fn stop(&mut self) {
        self.poll_worker = None;
        self.poll_at = None;
        self.session = MediaSession::idle();
        self.output = Output::default();
        self.subscribed = false;
    }

    pub(super) fn poll_session_when(&mut self, on: bool, now: Instant, tx: &mpsc::Sender<Message>) {
        if !on {
            self.poll_at = None;
            self.session = MediaSession::idle();
            return;
        }
        if self.poll_at.is_some_and(|at| at > now) {
            return;
        }
        let worker = self.poll_worker.get_or_insert_with(|| {
            let (trigger, rx) = mpsc::sync_channel(1);
            let tx = tx.clone();
            std::thread::Builder::new()
                .name("media-session".into())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        if tx
                            .send(Message::MediaSession(read_media_session()))
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .ok();
            trigger
        });
        let _ = worker.try_send(());
        self.poll_at = Some(now + MEDIA_POLL_INTERVAL);
    }

    pub(super) fn request_session_refresh(&mut self, now: Instant) {
        if self.poll_at.is_some() {
            self.poll_at = Some(now);
        }
    }

    pub(super) fn discover(
        &self,
        client: &Client,
        cfg: &Config,
        availability: &str,
        mpd_device_url: Option<&str>,
    ) -> Result<()> {
        let mut device = mqtt_device(cfg);
        let origin = mqtt_origin();
        if let Some(url) = mpd_device_url.filter(|_| cfg.exposes(Entity::MediaPlayer)) {
            device["configuration_url"] = json!(url);
        }
        let online = json!({"topic": availability});
        let publish = |component: &str,
                       id: &str,
                       name: &str,
                       icon: &str,
                       entity: Entity,
                       mut config: serde_json::Value| {
            let unique = format!("hexa_agent_{}_{id}", cfg.node);
            config["name"] = json!(name);
            config["icon"] = json!(icon);
            config["unique_id"] = json!(unique);
            config["default_entity_id"] = json!(format!("{component}.{}_{id}", cfg.node));
            config["device"] = device.clone();
            config["origin"] = origin.clone();
            config["command_topic"] = json!(self.command_topic);
            config["retain"] = json!(false);
            apply_category(&mut config, entity.ha_category());
            client.try_publish(
                format!("homeassistant/{component}/{unique}/config"),
                config.to_string(),
                RETAINED,
            )
        };
        let speaker_availability = |field| {
            json!([
                online,
                {
                    "topic": self.state_topic,
                    "value_template": format!("{{{{ 'online' if value_json.{field} is not none else 'offline' }}}}"),
                }
            ])
        };
        if cfg.exposes(Entity::SpeakerVolume) && self.subscribed {
            publish(
                "number",
                "speaker_volume",
                "Speaker volume",
                "mdi:volume-high",
                Entity::SpeakerVolume,
                json!({
                    "state_topic": self.state_topic, "value_template": "{{ value_json.volume }}",
                    "command_template": "VOLUME {{ value }}",
                    "availability": speaker_availability("volume"), "availability_mode": "all",
                    "min": 0, "max": 100, "step": 1, "mode": "slider", "unit_of_measurement": "%",
                    "qos": 1,
                }),
            )?;
        } else if !cfg.exposes(Entity::SpeakerVolume) {
            client.try_publish(
                format!(
                    "homeassistant/number/hexa_agent_{}_speaker_volume/config",
                    cfg.node
                ),
                "",
                RETAINED,
            )?;
        }
        if cfg.exposes(Entity::SpeakerMute) && self.subscribed {
            publish(
                "switch",
                "speaker_mute",
                "Speaker mute",
                "mdi:volume-mute",
                Entity::SpeakerMute,
                json!({
                    "state_topic": self.state_topic,
                    "value_template": "{{ 'None' if value_json.muted is none else ('ON' if value_json.muted else 'OFF') }}",
                    "payload_on": "MUTE ON", "payload_off": "MUTE OFF",
                    "state_on": "ON", "state_off": "OFF",
                    "availability": speaker_availability("muted"), "availability_mode": "all",
                    "qos": 1,
                }),
            )?;
        } else if !cfg.exposes(Entity::SpeakerMute) {
            client.try_publish(
                format!(
                    "homeassistant/switch/hexa_agent_{}_speaker_mute/config",
                    cfg.node
                ),
                "",
                RETAINED,
            )?;
        }
        if !cfg.exposes(Entity::SpeakerMute) && !cfg.exposes(Entity::SpeakerVolume) {
            // The retained state may contain the last volume and mute values.
            client.try_publish(&self.state_topic, "", RETAINED)?;
        }
        let media_controls = [
            (
                "media_play_pause",
                "Play/Pause",
                "mdi:play-pause",
                Media::PlayPause,
                Entity::PlayPause,
            ),
            (
                "media_previous",
                "Previous track",
                "mdi:skip-previous",
                Media::Previous,
                Entity::PreviousTrack,
            ),
            (
                "media_next",
                "Next track",
                "mdi:skip-next",
                Media::Next,
                Entity::NextTrack,
            ),
        ];
        for (id, name, icon, action, entity) in media_controls {
            if cfg.exposes(entity) && self.subscribed {
                publish(
                    "button",
                    id,
                    name,
                    icon,
                    entity,
                    json!({
                        "availability_topic": availability, "payload_press": action.payload(), "qos": 0,
                    }),
                )?;
            } else if !cfg.exposes(entity) {
                client.try_publish(
                    format!("homeassistant/button/hexa_agent_{}_{id}/config", cfg.node),
                    "",
                    RETAINED,
                )?;
            }
        }
        let media_player_unique = format!("hexa_agent_{}_media_player", cfg.node);
        let media_sensor_topic = format!("homeassistant/sensor/{media_player_unique}/config");
        if cfg.exposes(Entity::MediaPlayer) && self.subscribed {
            // MQTT Discovery sensor on the HexaAgent device; `device.configuration_url` links to the native HA MPD device.
            let mut config = json!({
                "name": "Media player",
                "icon": "mdi:cast-audio",
                "unique_id": media_player_unique,
                "default_entity_id": format!("sensor.{}_media_player", cfg.node),
                "device": device,
                "origin": origin,
                "state_topic": self.media_state_topic,
                "value_template": "{{ value_json.state | default('idle') }}",
                "json_attributes_topic": self.media_state_topic,
                "availability_topic": availability,
                "qos": 1,
            });
            apply_category(&mut config, Entity::MediaPlayer.ha_category());
            client.try_publish(media_sensor_topic, config.to_string(), RETAINED)?;
        } else if !cfg.exposes(Entity::MediaPlayer) {
            client.try_publish(media_sensor_topic, "", RETAINED)?;
            client.try_publish(&self.media_state_topic, "", RETAINED)?;
        }
        Ok(())
    }

    pub(super) fn publish(&self, client: &Client, cfg: &Config) -> Result<()> {
        let mut output = self.output;
        if !cfg.exposes(Entity::SpeakerVolume) {
            output.volume = None;
        }
        if !cfg.exposes(Entity::SpeakerMute) {
            output.muted = None;
        }
        client.try_publish(&self.state_topic, serde_json::to_string(&output)?, RETAINED)?;
        Ok(())
    }

    pub(super) fn publish_media_player(
        &self,
        client: &Client,
        session: &MediaSession,
        output: Output,
    ) -> Result<()> {
        let payload = media_player_payload(session, output);
        client.try_publish(&self.media_state_topic, payload.to_string(), RETAINED)?;
        Ok(())
    }

    pub(super) fn start(
        &mut self,
        action: Media,
        client: Option<&Client>,
        generation: u64,
        tx: &mpsc::Sender<Message>,
    ) {
        if self.busy {
            if let Some(client) = client {
                self.result(client, action, "busy");
            }
            return;
        }
        let tx = tx.clone();
        let current_state = self.session.state;
        match std::thread::Builder::new().spawn(move || {
            let result = control_media(action, current_state);
            let _ = tx.send(Message::MediaResult(generation, action, result));
        }) {
            Ok(_) => self.busy = true,
            Err(_) => {
                if let Some(client) = client {
                    self.result(client, action, "failed");
                }
            }
        }
    }

    pub(super) fn finish(
        &mut self,
        path: &Path,
        client: Option<&Client>,
        action: Media,
        result: Result<()>,
    ) {
        self.busy = false;
        let status = match result {
            Ok(()) => "accepted",
            Err(error) => {
                log(path, &format!("Playback {}: {error:#}", action.payload()));
                "failed"
            }
        };
        if let Some(client) = client {
            self.result(client, action, status);
        }
    }

    fn result(&self, client: &Client, action: Media, status: &str) {
        let payload = json!({"action": action.payload(), "status": status});
        let _ = client.try_publish(
            &self.result_topic,
            payload.to_string(),
            PublishOptions::new(QoS::AtLeastOnce),
        );
    }
}

pub(super) fn media_player_payload(session: &MediaSession, output: Output) -> serde_json::Value {
    json!({
        "state": session.state,
        "title": session.title,
        "artist": session.artist,
        "album": session.album,
        "app": session.app,
        "duration": session.duration,
        "position": session.position,
        "artwork_url": session.artwork_url,
        "volume": output.volume,
        "muted": output.muted,
    })
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg_attr(not(windows), allow(dead_code))]
fn normalize_source_app(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let before_bang = trimmed.split('!').next().unwrap_or(trimmed);
    if before_bang.contains('\\') || before_bang.ends_with(".exe") || before_bang.ends_with(".EXE")
    {
        crate::camera::windows_non_packaged_app_name(before_bang)
    } else {
        crate::camera::windows_packaged_app_name(before_bang)
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_playerctl_metadata(output: &str) -> MediaSession {
    let line = output.lines().next().unwrap_or("");
    let parts: Vec<&str> = line.split('\t').collect();
    if parts.is_empty() || parts[0].trim().is_empty() {
        return MediaSession::idle();
    }
    let state = match parts[0].trim() {
        "Playing" => "playing",
        "Paused" => "paused",
        _ => "idle",
    };
    let field = |index: usize| parts.get(index).and_then(|s| non_empty(s));
    let parse_us = |index: usize| {
        parts
            .get(index)?
            .trim()
            .parse::<u64>()
            .ok()
            .map(|us| us / 1_000_000)
    };
    let duration = parse_us(5).filter(|&s| s > 0);
    let position = parse_us(6);
    MediaSession {
        state,
        app: field(1),
        title: field(2),
        artist: field(3),
        album: field(4),
        duration,
        position,
        artwork_url: field(7),
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_macos_player_output(app: &str, duration_ms: bool, output: &str) -> Option<MediaSession> {
    let line = output.lines().next()?.trim_end_matches('\r');
    let parts: Vec<&str> = line.split('\t').collect();
    let state = match parts.first()?.trim().to_ascii_lowercase().as_str() {
        "playing" | "true" => "playing",
        "paused" | "false" => "paused",
        _ => return None,
    };
    let field = |index: usize| parts.get(index).and_then(|s| non_empty(s));
    let parse_secs = |index: usize, ms: bool| {
        let raw: f64 = parts.get(index)?.trim().parse().ok()?;
        let secs = if ms { raw / 1000.0 } else { raw };
        (secs.is_finite() && secs >= 0.0).then_some(secs.floor() as u64)
    };
    let duration = parse_secs(4, duration_ms).filter(|&s| s > 0);
    let position = parse_secs(5, false);
    Some(MediaSession {
        state,
        app: Some(app.to_owned()),
        title: field(1),
        artist: field(2),
        album: field(3),
        duration,
        position,
        artwork_url: field(6),
    })
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn youtube_thumbnail_url(page_url: &str) -> Option<String> {
    let parsed = url::Url::parse(page_url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let id = if host == "youtu.be" {
        parsed
            .path()
            .trim_matches('/')
            .split('/')
            .next()?
            .to_owned()
    } else if host == "youtube.com" || host.ends_with(".youtube.com") {
        if let Some(rest) = parsed.path().strip_prefix("/shorts/") {
            rest.split('/').next()?.to_owned()
        } else {
            parsed
                .query_pairs()
                .find_map(|(k, v)| (k == "v").then(|| v.into_owned()))?
        }
    } else {
        return None;
    };
    let valid = (6..=20).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then(|| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn clean_browser_title(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    // Strip unread/notification count prefix like `(13) `.
    if let Some(rest) = s.strip_prefix('(')
        && let Some((digits, after)) = rest.split_once(") ")
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        s = after.trim();
    }
    for suffix in [" - YouTube Music", " - YouTube", " - Twitch", " - Vimeo"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.trim();
        }
    }
    non_empty(s)
}

#[cfg(target_os = "macos")]
fn read_media_session() -> MediaSession {
    use objc2_app_kit::NSRunningApplication;
    use objc2_foundation::NSString;

    const PLAYERS: [(&str, &str, bool, &str); 4] = [
        (
            "com.spotify.client",
            "Spotify",
            true,
            r#"tell application "Spotify" to if player state is not stopped then return (player state as string) & (character id 9) & (name of current track) & (character id 9) & (artist of current track) & (character id 9) & (album of current track) & (character id 9) & ((duration of current track) as string) & (character id 9) & (player position as string) & (character id 9) & (artwork url of current track)"#,
        ),
        (
            "com.apple.Music",
            "Music",
            false,
            r#"tell application "Music" to if player state is not stopped then return (player state as string) & (character id 9) & (name of current track) & (character id 9) & (artist of current track) & (character id 9) & (album of current track) & (character id 9) & ((duration of current track) as string) & (character id 9) & (player position as string)"#,
        ),
        (
            "com.apple.TV",
            "TV",
            false,
            r#"tell application "TV" to if player state is not stopped then return (player state as string) & (character id 9) & (name of current track) & (character id 9) & (artist of current track) & (character id 9) & (album of current track) & (character id 9) & ((duration of current track) as string) & (character id 9) & (player position as string)"#,
        ),
        (
            "org.videolan.vlc",
            "VLC",
            false,
            r#"tell application "VLC" to if (name of current item) is not missing value then return (playing as string) & (character id 9) & (name of current item) & (character id 9) & "" & (character id 9) & "" & (character id 9) & ((duration of current item) as string) & (character id 9) & ((current time) as string)"#,
        ),
    ];

    let is_running = |bundle: &str| {
        objc2::rc::autoreleasepool(|_| {
            !NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(
                bundle,
            ))
            .is_empty()
        })
    };

    let mut paused = None;
    for (bundle, app, duration_ms, script) in PLAYERS {
        if !is_running(bundle) {
            continue;
        }
        if let Some(output) = run_macos_script(bundle, script)
            && let Some(mut session) = parse_macos_player_output(app, duration_ms, &output)
        {
            if session.artwork_url.is_none() && bundle == "com.apple.Music" {
                session.artwork_url =
                    macos_music_artwork_url(session.title.as_deref(), session.artist.as_deref());
            }
            if session.artwork_url.is_none() {
                session.artwork_url = macos_bundle_icon_url(bundle);
            }
            if session.state == "playing" {
                return session;
            }
            if paused.is_none() {
                paused = Some(session);
            }
        }
    }

    // Fallback to CoreAudio active output processes (zero permissions needed) + browser tab metadata & artwork.
    if let Some((bundle, app, app_path)) = crate::audio::active_output_apps().into_iter().next() {
        let (title, page_url) = bundle
            .as_deref()
            .and_then(read_macos_browser_tab)
            .unwrap_or((None, None));
        let artwork_url = page_url
            .as_deref()
            .and_then(youtube_thumbnail_url)
            .or_else(|| app_path.as_deref().and_then(macos_app_icon_url))
            .or_else(|| bundle.as_deref().and_then(macos_bundle_icon_url));
        return MediaSession {
            state: "playing",
            app: Some(app),
            title,
            artwork_url,
            ..MediaSession::idle()
        };
    }

    paused.unwrap_or_else(MediaSession::idle)
}

#[cfg(target_os = "macos")]
fn read_macos_browser_tab(bundle: &str) -> Option<(Option<String>, Option<String>)> {
    let script = match bundle {
        "com.apple.Safari" => {
            r#"tell application "Safari"
                if (count of windows) is 0 then return ""
                set t to current tab of front window
                set u to URL of t
                set n to name of t
                if u contains "youtube.com/watch" or u contains "youtu.be/" or u contains "music.youtube.com/watch" then
                    return n & (character id 9) & u
                end if
                repeat with w in windows
                    repeat with bt in tabs of w
                        set bu to URL of bt
                        if bu contains "youtube.com/watch" or bu contains "youtu.be/" or bu contains "music.youtube.com/watch" then
                            return (name of bt) & (character id 9) & bu
                        end if
                    end repeat
                end repeat
                return n & (character id 9) & u
            end tell"#
        }
        "net.imput.helium"
        | "com.google.Chrome"
        | "com.brave.Browser"
        | "com.microsoft.edgemac"
        | "company.thebrowser.Browser" => {
            let app = match bundle {
                "net.imput.helium" => "Helium",
                "com.google.Chrome" => "Google Chrome",
                "com.brave.Browser" => "Brave Browser",
                "com.microsoft.edgemac" => "Microsoft Edge",
                "company.thebrowser.Browser" => "Arc",
                _ => return None,
            };
            let script = format!(
                r#"tell application "{app}"
                    if (count of windows) is 0 then return ""
                    set t to active tab of front window
                    set u to URL of t
                    set n to title of t
                    if u contains "youtube.com/watch" or u contains "youtu.be/" or u contains "music.youtube.com/watch" then
                        return n & (character id 9) & u
                    end if
                    repeat with w in windows
                        repeat with bt in tabs of w
                            set bu to URL of bt
                            if bu contains "youtube.com/watch" or bu contains "youtu.be/" or bu contains "music.youtube.com/watch" then
                                return (title of bt) & (character id 9) & bu
                            end if
                        end repeat
                    end repeat
                    return n & (character id 9) & u
                end tell"#
            );
            let out = run_macos_script(bundle, &script)?;
            let (title, url) = match out.split_once('\t') {
                Some((t, u)) => (clean_browser_title(t), non_empty(u)),
                None => (clean_browser_title(&out), None),
            };
            return Some((title, url));
        }
        _ => return None,
    };
    let out = run_macos_script(bundle, script)?;
    let (title, url) = match out.split_once('\t') {
        Some((t, u)) => (clean_browser_title(t), non_empty(u)),
        None => (clean_browser_title(&out), None),
    };
    Some((title, url))
}

#[cfg(target_os = "macos")]
fn macos_music_artwork_url(title: Option<&str>, artist: Option<&str>) -> Option<String> {
    use std::sync::{Mutex, OnceLock};

    type MusicArtCache = Mutex<Option<(String, Option<String>)>>;
    let key = format!("{}|{}", title.unwrap_or(""), artist.unwrap_or(""));
    static CACHE: OnceLock<MusicArtCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some((cached_key, cached_url)) = cache.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        && cached_key == &key
    {
        return cached_url.clone();
    }

    let art_path = std::env::temp_dir().join(format!("hexa-music-art-{}.img", std::process::id()));
    let path_str = art_path.to_str()?;
    let script = format!(
        r#"tell application "Music"
            if (count of artworks of current track) > 0 then
                set rawData to raw data of artwork 1 of current track
                set outFile to open for access POSIX file "{path_str}" with write permission
                set eof outFile to 0
                write rawData to outFile
                close access outFile
                return "ok"
            end if
        end tell"#
    );
    let url = run_macos_script("com.apple.Music", &script)
        .filter(|s| s == "ok")
        .and_then(|_| url::Url::from_file_path(&art_path).ok())
        .map(|u| u.to_string());
    *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, url.clone()));
    url
}

#[cfg(target_os = "macos")]
fn macos_bundle_icon_url(bundle_id: &str) -> Option<String> {
    use objc2_app_kit::NSRunningApplication;
    use objc2_foundation::NSString;

    let app_path = objc2::rc::autoreleasepool(|_| {
        NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(
            bundle_id,
        ))
        .iter()
        .find_map(|app| {
            app.bundleURL()?
                .path()
                .map(|p| std::path::PathBuf::from(p.to_string()))
        })
    })?;
    macos_app_icon_url(&app_path)
}

#[cfg(target_os = "macos")]
fn macos_app_icon_url(app_path: &Path) -> Option<String> {
    use std::{
        collections::BTreeMap,
        process::{Command, Stdio},
        sync::{Mutex, OnceLock},
    };

    static ICONS: OnceLock<Mutex<BTreeMap<std::path::PathBuf, Option<String>>>> = OnceLock::new();
    let cache = ICONS.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(app_path)
    {
        return cached.clone();
    }

    let url = (|| -> Option<String> {
        let plist = app_path.join("Contents/Info.plist");
        let icon_name_out = Command::new("/usr/bin/defaults")
            .args(["read", plist.to_str()?, "CFBundleIconFile"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let mut icon_name = String::from_utf8_lossy(&icon_name_out.stdout)
            .trim()
            .to_owned();
        if icon_name.is_empty() {
            return None;
        }
        if !icon_name.ends_with(".icns") {
            icon_name.push_str(".icns");
        }
        let icns = app_path.join("Contents/Resources").join(icon_name);
        if !icns.is_file() {
            return None;
        }
        let hash: u64 = app_path
            .to_string_lossy()
            .bytes()
            .fold(14_695_981_039_346_656_037u64, |h, b| {
                h.wrapping_mul(1_099_511_628_211) ^ u64::from(b)
            });
        let png = std::env::temp_dir().join(format!("hexa-app-icon-{hash:016x}.png"));
        let status = Command::new("/usr/bin/sips")
            .args([
                "-s",
                "format",
                "png",
                "-z",
                "256",
                "256",
                icns.to_str()?,
                "--out",
                png.to_str()?,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?;
        status
            .success()
            .then(|| url::Url::from_file_path(&png).ok().map(|u| u.to_string()))
            .flatten()
    })();

    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(app_path.to_path_buf(), url.clone());
    url
}

#[cfg(target_os = "macos")]
fn run_macos_script(bundle: &str, script: &str) -> Option<String> {
    use std::{
        collections::{BTreeMap, BTreeSet},
        process::{Command, Stdio},
        sync::{Mutex, OnceLock},
        thread,
    };

    // Back off 60s after Automation denial so macOS doesn't spam errors, while recovering if user grants access.
    static BACKOFF: OnceLock<Mutex<BTreeMap<String, Instant>>> = OnceLock::new();
    static SEEN: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    let backoff = BACKOFF.get_or_init(|| Mutex::new(BTreeMap::new()));
    let now = Instant::now();
    if backoff
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(bundle)
        .is_some_and(|&until| now < until)
    {
        return None;
    }
    let first_attempt = SEEN
        .get_or_init(|| Mutex::new(BTreeSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(bundle.to_owned());

    let mut child = Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    // Give the first query enough time for the user to approve the macOS Automation prompt.
    let timeout = if first_attempt {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(3)
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                backoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(bundle.to_owned(), Instant::now() + Duration::from_secs(60));
                return None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(_) => return None,
        }
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("-1743") || stderr.contains("Not authorized") {
            backoff
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(bundle.to_owned(), Instant::now() + Duration::from_secs(60));
        }
        return None;
    }
    non_empty(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(target_os = "linux")]
fn read_media_session() -> MediaSession {
    let Ok(output) = std::process::Command::new("timeout")
        .args([
            "--kill-after=1s",
            "2s",
            "playerctl",
            "metadata",
            "--format",
            "{{status}}\t{{playerName}}\t{{title}}\t{{artist}}\t{{album}}\t{{mpris:length}}\t{{position}}\t{{mpris:artUrl}}",
        ])
        .output()
    else {
        return MediaSession::idle();
    };
    if !output.status.success() {
        return MediaSession::idle();
    }
    parse_playerctl_metadata(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(windows)]
fn read_media_session() -> MediaSession {
    use ::windows::{
        Media::Control::{
            GlobalSystemMediaTransportControlsSessionManager as Sessions,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
        },
        Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    };
    // SAFETY: Initializes WinRT on the dedicated polling thread; paired with `RoUninitialize`.
    if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
        return MediaSession::idle();
    }
    let session = (|| -> Result<MediaSession> {
        let current = Sessions::RequestAsync()?.get()?.GetCurrentSession()?;
        let status = current.GetPlaybackInfo()?.PlaybackStatus()?;
        let state = match status {
            Status::Playing => "playing",
            Status::Paused => "paused",
            _ => "idle",
        };
        let app = current
            .SourceAppUserModelId()
            .ok()
            .and_then(|id| normalize_source_app(&id.to_string()));
        let (title, artist, album) = current
            .TryGetMediaPropertiesAsync()
            .ok()
            .and_then(|op| op.get().ok())
            .map(|props| {
                (
                    props.Title().ok().and_then(|s| non_empty(&s.to_string())),
                    props.Artist().ok().and_then(|s| non_empty(&s.to_string())),
                    props
                        .AlbumTitle()
                        .ok()
                        .and_then(|s| non_empty(&s.to_string())),
                )
            })
            .unwrap_or((None, None, None));
        let (duration, position) = current
            .GetTimelineProperties()
            .ok()
            .map(|timeline| {
                let end = timeline
                    .EndTime()
                    .ok()
                    .map(|t| t.Duration)
                    .filter(|&d| d > 0)
                    .map(|d| (d / 10_000_000) as u64);
                let pos = timeline
                    .Position()
                    .ok()
                    .map(|t| t.Duration)
                    .filter(|&d| d >= 0)
                    .map(|d| (d / 10_000_000) as u64);
                (end, pos)
            })
            .unwrap_or((None, None));
        Ok(MediaSession {
            state,
            title,
            artist,
            album,
            app,
            duration,
            position,
            artwork_url: None,
        })
    })()
    .unwrap_or_else(|_| MediaSession::idle());
    // SAFETY: Paired with the successful `RoInitialize` above on this thread.
    unsafe { RoUninitialize() };
    session
}

#[cfg(target_os = "macos")]
fn control_media(action: Media, current_state: &str) -> Result<()> {
    use crate::macos_key_access::{
        MEDIA_KEY_ARG, MR_NEXT_TRACK, MR_PAUSE, MR_PLAY, MR_PREVIOUS_TRACK, MR_STOP,
        MR_TOGGLE_PLAY_PAUSE, PERMISSION_DENIED, send_media_remote_command, settings_name,
    };
    use std::process::Command;

    // Route directly to macOS's active Now Playing client (browsers, Spotify, VLC, Music, etc.)
    // so `rcd` does not hijack synthetic HID media keys to Apple Music.
    let mr_cmd = match action {
        Media::Play => MR_PLAY,
        Media::Pause => MR_PAUSE,
        Media::Stop => MR_STOP,
        Media::PlayPause => MR_TOGGLE_PLAY_PAUSE,
        Media::Next => MR_NEXT_TRACK,
        Media::Previous => MR_PREVIOUS_TRACK,
    };
    if send_media_remote_command(mr_cmd) {
        return Ok(());
    }

    // Fallback: avoid toggling the wrong direction when MPD sends explicit Play/Pause/Stop.
    match action {
        Media::Play if current_state == "playing" => return Ok(()),
        Media::Pause | Media::Stop if current_state != "playing" => return Ok(()),
        _ => {}
    }

    // CoreGraphics caches CGPreflightPostEventAccess in the resident process; run in a fresh child like lock().
    let key = match action {
        Media::Play | Media::Pause | Media::Stop | Media::PlayPause => "play_pause",
        Media::Next => "next",
        Media::Previous => "previous",
    };
    let executable = std::env::current_exe().context("Finding HexaAgent for media keys")?;
    let mut child = Command::new(executable)
        .args([MEDIA_KEY_ARG, key])
        .spawn()
        .context("Starting macOS media key helper")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .context("Waiting for macOS media key helper")?
        {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("macOS media key helper timed out");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if status.code() == Some(i32::from(PERMISSION_DENIED)) {
        anyhow::bail!(
            "Enable HexaAgent in System Settings → Privacy & Security → {} to send media keys",
            settings_name()
        );
    }
    anyhow::ensure!(
        status.success(),
        "macOS media key helper failed with exit status {status}"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn control_media(action: Media, _current_state: &str) -> Result<()> {
    let command = match action {
        Media::Play => "play",
        Media::Pause => "pause",
        Media::Stop => "stop",
        Media::PlayPause => "play-pause",
        Media::Previous => "previous",
        Media::Next => "next",
    };
    let output = std::process::Command::new("timeout")
        .args(["--kill-after=1s", "5s", "playerctl", command])
        .output()
        .context("Could not run playerctl")?;
    anyhow::ensure!(
        output.status.success(),
        "playerctl {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(windows)]
fn control_media(action: Media, _current_state: &str) -> Result<()> {
    use ::windows::{
        Media::Control::GlobalSystemMediaTransportControlsSessionManager as Sessions,
        Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    };
    // SAFETY: Initializes WinRT on this dedicated thread; paired with `RoUninitialize` below.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
    let result = (|| -> Result<()> {
        let session = Sessions::RequestAsync()?
            .get()?
            .GetCurrentSession()
            .context("No controllable Windows media session")?;
        let operation = match action {
            Media::Play => session.TryPlayAsync(),
            Media::Pause => session.TryPauseAsync(),
            Media::Stop => session.TryStopAsync(),
            Media::PlayPause => session.TryTogglePlayPauseAsync(),
            Media::Previous => session.TrySkipPreviousAsync(),
            Media::Next => session.TrySkipNextAsync(),
        }?;
        anyhow::ensure!(
            operation.get()?,
            "The Windows media session rejected the action"
        );
        Ok(())
    })();
    // SAFETY: Paired with the successful `RoInitialize` above on this thread.
    unsafe { RoUninitialize() };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_media_keys_round_trip_through_core_graphics() -> Result<()> {
        use objc2_app_kit::{NSEvent, NSEventType};

        for key in [16, 17, 18] {
            let [down, up] = crate::macos_key_access::build_media_keys(key)?;
            for (event, phase) in [(down, 0x0a00), (up, 0x0b00)] {
                let event = NSEvent::eventWithCGEvent(&event).context("Missing AppKit event")?;
                assert_eq!(event.r#type(), NSEventType::SystemDefined);
                assert_eq!(event.subtype().0, 8);
                assert_eq!(event.data1(), (key << 16) | phase);
            }
        }
        Ok(())
    }

    #[test]
    fn accepts_slider_payloads_and_rejects_invalid_values() {
        assert_eq!(
            parse(b"VOLUME 42.0"),
            Some(Action::Output(OutputCommand::Volume(0.42)))
        );
        assert_eq!(
            parse(b"VOLUME 0"),
            Some(Action::Output(OutputCommand::Volume(0.0)))
        );
        assert_eq!(
            parse(b"VOLUME 100"),
            Some(Action::Output(OutputCommand::Volume(1.0)))
        );
        assert_eq!(
            parse(b"MUTE OFF"),
            Some(Action::Output(OutputCommand::Mute(false)))
        );
        assert_eq!(parse(b"PLAY"), Some(Action::Media(Media::Play)));
        assert_eq!(parse(b"PAUSE"), Some(Action::Media(Media::Pause)));
        assert_eq!(parse(b"STOP"), Some(Action::Media(Media::Stop)));
        assert_eq!(parse(b"PLAY_PAUSE"), Some(Action::Media(Media::PlayPause)));
        for invalid in [
            b"VOLUME -0.1".as_slice(),
            b"VOLUME NaN",
            b"VOLUME inf",
            b"VOLUME 100.1",
            b"OFF",
        ] {
            assert_eq!(parse(invalid), None);
        }
    }

    #[test]
    fn parses_playerctl_metadata_and_windows_source_apps() {
        let session = parse_playerctl_metadata(
            "Playing\tspotify\tBohemian Rhapsody\tQueen\tA Night at the Opera\t354000000\t42000000\thttps://i.scdn.co/image/abc\n",
        );
        assert_eq!(
            session,
            MediaSession {
                state: "playing",
                app: Some("spotify".into()),
                title: Some("Bohemian Rhapsody".into()),
                artist: Some("Queen".into()),
                album: Some("A Night at the Opera".into()),
                duration: Some(354),
                position: Some(42),
                artwork_url: Some("https://i.scdn.co/image/abc".into()),
            }
        );
        assert_eq!(parse_playerctl_metadata(""), MediaSession::idle());
        assert_eq!(
            normalize_source_app("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify").as_deref(),
            Some("SpotifyMusic")
        );
        assert_eq!(
            normalize_source_app("chrome.exe").as_deref(),
            Some("chrome")
        );

        let spotify = parse_macos_player_output(
            "Spotify",
            true,
            "playing\tBella Ci Dormi\tPiers Faccini\tSongs I Love Volume II\t238987\t134.746\thttps://i.scdn.co/image/art1\n",
        )
        .unwrap();
        assert_eq!(
            spotify,
            MediaSession {
                state: "playing",
                app: Some("Spotify".into()),
                title: Some("Bella Ci Dormi".into()),
                artist: Some("Piers Faccini".into()),
                album: Some("Songs I Love Volume II".into()),
                duration: Some(238),
                position: Some(134),
                artwork_url: Some("https://i.scdn.co/image/art1".into()),
            }
        );
        let vlc =
            parse_macos_player_output("VLC", false, "false\tMovie.mkv\t\t\t3600\t120\n").unwrap();
        assert_eq!(vlc.state, "paused");
        assert_eq!(vlc.title.as_deref(), Some("Movie.mkv"));
        assert_eq!(vlc.duration, Some(3600));
        assert_eq!(
            parse_macos_player_output("Music", false, "stopped\t\t\t\t0\t0"),
            None
        );

        assert_eq!(
            youtube_thumbnail_url("https://www.youtube.com/watch?v=-V_CUW6mZTQ&t=12s").as_deref(),
            Some("https://i.ytimg.com/vi/-V_CUW6mZTQ/hqdefault.jpg")
        );
        assert_eq!(
            youtube_thumbnail_url("https://music.youtube.com/watch?v=dQw4w9WgXcQ").as_deref(),
            Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg")
        );
        assert_eq!(
            youtube_thumbnail_url("https://youtu.be/dQw4w9WgXcQ").as_deref(),
            Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg")
        );
        assert_eq!(youtube_thumbnail_url("https://example.com/page"), None);
        assert_eq!(
            clean_browser_title("(13) Lock Breakers Shut!? (LATITY-019) - YouTube").as_deref(),
            Some("Lock Breakers Shut!? (LATITY-019)")
        );
    }
}
