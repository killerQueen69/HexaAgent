use super::{
    Control, Input, Inputs, Notify, Output, OutputCommand, Snapshot, WatchEvent, volume_percent,
};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::{
    cell::Cell,
    collections::BTreeMap,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub struct Audio;

impl Audio {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }

    pub fn inputs(&self) -> Result<Inputs> {
        let output = pactl(&["--format=json", "list", "sources"])?;
        parse_sources(&output, || {
            pactl(&["--format=json", "list", "source-outputs"])
                .and_then(|output| parse_clients(&output))
                .ok()
        })
    }

    pub(crate) fn output(&self) -> Result<Output> {
        #[derive(Deserialize)]
        struct Sink {
            name: String,
            mute: bool,
            volume: BTreeMap<String, serde_json::Value>,
        }
        let name = String::from_utf8(pactl(&["get-default-sink"])?)?;
        let sinks =
            serde_json::from_slice::<Vec<Sink>>(&pactl(&["--format=json", "list", "sinks"])?)?;
        let sink = sinks
            .into_iter()
            .find(|sink| sink.name == name.trim())
            .context("No default PulseAudio output")?;
        let volume = sink
            .volume
            .values()
            .filter_map(|channel| channel["value"].as_u64())
            .max();
        Ok(Output {
            volume: volume.and_then(|value| volume_percent(value as f32 / 65_536.0)),
            muted: Some(sink.mute),
        })
    }

    pub(crate) fn set_output(&self, command: OutputCommand) -> Result<()> {
        match command {
            OutputCommand::Volume(scalar) => {
                // A single scalar keeps the current channel balance in PulseAudio.
                let volume = format!("{}%", scalar * 100.0);
                pactl(&["set-sink-volume", "@DEFAULT_SINK@", &volume])?;
            }
            OutputCommand::Mute(muted) => {
                pactl(&[
                    "set-sink-mute",
                    "@DEFAULT_SINK@",
                    if muted { "1" } else { "0" },
                ])?;
            }
        }
        Ok(())
    }

    pub(crate) fn watch(&self, notify: Notify) -> Result<Watch> {
        let stopping = Arc::new(AtomicBool::new(false));
        let (ready, proof) = mpsc::sync_channel(1);
        let mut ready = Some(ready);
        let signal = notify.clone();
        let audio = Observer::start(
            "pactl",
            &["subscribe"],
            stopping.clone(),
            move |line| {
                if let Some(facility) = pulse_facility(line) {
                    if let Some(ready) = ready.take() {
                        signal(WatchEvent::Ready);
                        let _ = ready.try_send(());
                    }
                    if matches!(facility, "source" | "source-output" | "server" | "card") {
                        signal(WatchEvent::Changed);
                    }
                    if matches!(facility, "sink" | "server" | "card") {
                        signal(WatchEvent::Playback);
                    }
                }
            },
            notify.clone(),
            WatchEvent::Failed,
        )?;

        let signal = notify.clone();
        let own_session = std::env::var("XDG_SESSION_ID")
            .ok()
            .filter(|s| !s.is_empty());
        let power = Observer::start(
            "gdbus",
            &["monitor", "--system", "--dest", "org.freedesktop.login1"],
            stopping.clone(),
            move |line| {
                if let Some(event) = power_event(line, own_session.as_deref()) {
                    signal(event);
                }
            },
            notify.clone(),
            WatchEvent::PowerLost,
        )
        .inspect_err(|_| notify(WatchEvent::PowerLost))
        .ok();

        let probe = thread::Builder::new()
            .spawn(move || {
                // pactl prints no subscription ACK. Opening a short-lived client
                // produces server events and proves that the reader sees them.
                let deadline = Instant::now() + Duration::from_secs(3);
                while !stopping.load(Ordering::Acquire) && Instant::now() < deadline {
                    let _ = pactl(&["info"]);
                    match proof.recv_timeout(Duration::from_millis(100)) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
                if !stopping.load(Ordering::Acquire) {
                    notify(WatchEvent::Failed);
                }
            })
            .context("Could not start the PulseAudio subscription probe")?;
        Ok(Watch {
            audio,
            power,
            probe: Some(probe),
        })
    }
}

pub(crate) struct Watch {
    audio: Observer,
    power: Option<Observer>,
    probe: Option<JoinHandle<()>>,
}

impl Watch {
    pub(crate) fn refresh(&mut self, _audio: &Audio) -> Result<()> {
        Ok(()) // The server-wide subscription includes new devices and streams.
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.audio.stopping.store(true, Ordering::Release);
        self.audio.stop();
        if let Some(power) = &mut self.power {
            power.stop();
        }
        if let Some(probe) = self.probe.take() {
            let _ = probe.join();
        }
    }
}

struct Observer {
    child: Child,
    reader: Option<JoinHandle<()>>,
    stopping: Arc<AtomicBool>,
}

impl Observer {
    fn start(
        program: &str,
        args: &[&str],
        stopping: Arc<AtomicBool>,
        mut on_line: impl FnMut(&str) + Send + 'static,
        notify: Notify,
        lost: WatchEvent,
    ) -> Result<Self> {
        let mut child = Command::new("stdbuf")
            .args(["-oL", program])
            .args(args)
            .env("LC_ALL", "C")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Could not start {program} observer"))?;
        let stdout = child.stdout.take().expect("observer stdout was piped");
        let stop = stopping.clone();
        let reader = thread::Builder::new().spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if stop.load(Ordering::Acquire) {
                    return;
                }
                on_line(&line);
            }
            if !stop.load(Ordering::Acquire) {
                notify(lost);
            }
        });
        let reader = match reader {
            Ok(reader) => reader,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error)
                    .with_context(|| format!("Could not read {program} notifications"));
            }
        };
        Ok(Self {
            child,
            reader: Some(reader),
            stopping,
        })
    }

    fn stop(&mut self) {
        if let Some(reader) = self.reader.take() {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = reader.join();
        }
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn pulse_facility(line: &str) -> Option<&str> {
    let (_, object) = line.strip_prefix("Event '")?.split_once("' on ")?;
    Some(object.split_once(" #")?.0)
}

fn power_event(line: &str, own_session: Option<&str>) -> Option<WatchEvent> {
    if line.starts_with("The name org.freedesktop.login1 ") {
        if line.contains(" is owned by ") {
            return Some(WatchEvent::PowerReady);
        }
        if line.ends_with(" does not have an owner") {
            return Some(WatchEvent::PowerLost);
        }
    }
    // SessionRemoved is emitted after logind has removed the login session, so it
    // is a best-effort logout signal. The manager sends the unescaped ID.
    if let Some(id) = own_session {
        let removed = format!(
            "/org/freedesktop/login1: org.freedesktop.login1.Manager.SessionRemoved ('{id}',"
        );
        if line.starts_with(&removed) {
            return Some(WatchEvent::SessionEnding);
        }
        // logind session object paths end with `/<id>` or `/_<id>`.
        if let Some(path) = line
            .strip_prefix("/org/freedesktop/login1/session/")
            .and_then(|rest| rest.split_once(": "))
            .filter(|(obj, _)| *obj == id || obj.strip_prefix('_') == Some(id))
            .map(|(_, body)| body)
        {
            if path.starts_with("org.freedesktop.login1.Session.Lock ")
                || path.contains("'LockedHint': <true>")
            {
                return Some(WatchEvent::SessionLocked);
            }
            if path.starts_with("org.freedesktop.login1.Session.Unlock ")
                || path.contains("'LockedHint': <false>")
            {
                return Some(WatchEvent::SessionUnlocked);
            }
        }
    }
    match line
        .split_once("org.freedesktop.login1.Manager.PrepareForSleep ")?
        .1
    {
        "(true,)" => Some(WatchEvent::Suspended),
        "(false,)" => Some(WatchEvent::Resumed),
        _ => None,
    }
}

#[derive(Deserialize)]
struct Source {
    index: u32,
    name: String,
    monitor_source: String,
    mute: bool,
    state: String,
}

#[derive(Deserialize)]
struct SourceOutput {
    source: u32,
    corked: bool,
    #[serde(default)]
    resample_method: Option<String>,
    #[serde(rename = "properties", alias = "proplist", default)]
    proplist: BTreeMap<String, serde_json::Value>,
}

type Clients = BTreeMap<u32, Vec<Option<String>>>;

fn parse_clients(output: &[u8]) -> Result<Clients> {
    let streams: Vec<SourceOutput> = serde_json::from_slice(output)?;
    let mut clients = Clients::new();
    for stream in streams
        .into_iter()
        .filter(|stream| !stream.corked && stream.resample_method.as_deref() != Some("peaks"))
    {
        let name = ["application.name", "application.process.binary"]
            .iter()
            .filter_map(|key| stream.proplist.get(*key)?.as_str())
            .find(|name| !name.trim().is_empty())
            .map(str::to_owned);
        clients.entry(stream.source).or_default().push(name);
    }
    Ok(clients)
}

fn parse_sources(output: &[u8], load_clients: impl FnOnce() -> Option<Clients>) -> Result<Inputs> {
    let sources: Vec<serde_json::Value> =
        serde_json::from_slice(output).context("Invalid pactl source list")?;
    let mut clients = if sources
        .iter()
        .any(|source| source["state"] == "RUNNING" && source["monitor_source"] == "")
    {
        load_clients()
    } else {
        Some(Clients::new())
    };
    let mut inputs = Inputs::default();
    for value in sources {
        inputs.add((|| {
            let source: Source = serde_json::from_value(value).context("Invalid pactl source")?;
            if !source.monitor_source.is_empty() {
                return Ok(None);
            }
            // pactl interprets numeric strings as indexes and @…@ as aliases.
            anyhow::ensure!(
                !source.name.is_empty()
                    && !source.name.starts_with('@')
                    && source.name.trim_start_matches('+').parse::<u32>().is_err(),
                "Unsupported PulseAudio source name"
            );
            Ok(Some(Device {
                name: source.name,
                listed_mute: Cell::new(Some(source.mute)),
                capture_clients: clients.as_mut().map(|clients| {
                    if source.state == "RUNNING" {
                        clients.remove(&source.index).unwrap_or_default()
                    } else {
                        Vec::new()
                    }
                }),
            }))
        })());
    }
    Ok(inputs)
}

struct Device {
    name: String,
    // A device lives for one reconciliation. Reuse the enumerated state until a write,
    // then query the server so the privacy engine can verify the result.
    listed_mute: Cell<Option<bool>>,
    capture_clients: Option<Vec<Option<String>>>,
}

impl Input for Device {
    fn id(&self) -> &str {
        &self.name
    }

    fn capture_clients(&self) -> Option<&[Option<String>]> {
        self.capture_clients.as_deref()
    }

    fn read(&self) -> Result<Snapshot> {
        let muted = match self.listed_mute.get() {
            Some(muted) => muted,
            None => match pactl(&["--", "get-source-mute", &self.name])?.as_slice() {
                b"Mute: yes\n" => true,
                b"Mute: no\n" => false,
                _ => anyhow::bail!("Invalid pactl mute reply"),
            },
        };
        Ok(vec![Control {
            selector: 0,
            element: 0,
            value: u8::from(muted).into(),
            mute_flag: true,
        }])
    }

    fn write(&self, control: &Control) -> Result<()> {
        self.listed_mute.set(None);
        let mute = if control.muted() { "1" } else { "0" };
        pactl(&["--", "set-source-mute", &self.name, mute])?;
        Ok(())
    }
}

fn pactl(args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("timeout")
        .args(["--signal=KILL", "1s", "pactl"])
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .context("Could not run pactl with timeout")?;
    anyhow::ensure!(
        output.status.success(),
        "pactl {} failed ({}): {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_audio_and_logind_events() {
        assert_eq!(
            pulse_facility("Event 'change' on source #4"),
            Some("source")
        );
        assert_eq!(
            pulse_facility("Event 'new' on source-output #10"),
            Some("source-output")
        );
        assert_eq!(pulse_facility("Connection failure"), None);
        assert_eq!(
            power_event("The name org.freedesktop.login1 is owned by :1.2", None),
            Some(WatchEvent::PowerReady)
        );
        assert_eq!(
            power_event(
                "The name org.freedesktop.login1 does not have an owner",
                None
            ),
            Some(WatchEvent::PowerLost)
        );
        assert_eq!(
            power_event(
                "/org/freedesktop/login1: org.freedesktop.login1.Manager.PrepareForSleep (true,)",
                None
            ),
            Some(WatchEvent::Suspended)
        );
        assert_eq!(
            power_event(
                "/org/freedesktop/login1: org.freedesktop.login1.Manager.PrepareForSleep (false,)",
                None
            ),
            Some(WatchEvent::Resumed)
        );
        assert_eq!(
            power_event(
                "/org/freedesktop/login1: org.freedesktop.login1.Manager.SessionRemoved ('c7', objectpath '/org/freedesktop/login1/session/_c7')",
                Some("c7"),
            ),
            Some(WatchEvent::SessionEnding)
        );
        assert_eq!(
            power_event(
                "/org/freedesktop/login1: org.freedesktop.login1.Manager.SessionRemoved ('c8', objectpath '/org/freedesktop/login1/session/_c8')",
                Some("c7"),
            ),
            None
        );
        assert_eq!(
            power_event(
                "/org/freedesktop/login1/session/_c7: org.freedesktop.login1.Session.Lock ()",
                Some("c7"),
            ),
            Some(WatchEvent::SessionLocked)
        );
        assert_eq!(
            power_event(
                "/org/freedesktop/login1/session/_c7: org.freedesktop.DBus.Properties.PropertiesChanged ('org.freedesktop.login1.Session', {'LockedHint': <false>}, @as [])",
                Some("c7"),
            ),
            Some(WatchEvent::SessionUnlocked)
        );
        assert_eq!(
            power_event(
                "/org/freedesktop/login1/session/_c8: org.freedesktop.login1.Session.Lock ()",
                Some("c7"),
            ),
            None
        );
    }

    #[test]
    fn lists_microphones_by_name_and_skips_output_monitors() -> Result<()> {
        let clients = parse_clients(
            br#"[
                {"source":1,"corked":false,"proplist":{"application.name":"Monitor"}},
                {"source":2,"corked":false,"properties":{"application.name":"Discord"}},
                {"source":2,"corked":true,"proplist":{"application.name":"Paused"}},
                {"source":2,"corked":false,"resample_method":"peaks","proplist":{"application.name":"Volume Control"}},
                {"source":3,"corked":false,"proplist":{"application.name":"Idle"}}
            ]"#,
        )?;
        let inputs = parse_sources(
            br#"[
                {"index":1,"name":"alsa_output.speakers.monitor","monitor_source":"alsa_output.speakers","mute":false,"state":"RUNNING"},
                {"index":2,"name":"alsa_input.internal","monitor_source":"","mute":false,"state":"RUNNING"},
                {"index":3,"name":"alsa_input.usb","monitor_source":"","mute":true,"state":"IDLE"}
            ]"#,
            || Some(clients),
        )?;
        inputs.check(Ok(()))?;
        assert_eq!(inputs.devices.len(), 2);
        assert_eq!(inputs.devices[0].id(), "alsa_input.internal");
        assert_eq!(inputs.capture().clients, [Some("Discord".into())].into());
        assert!(!inputs.devices[0].read()?[0].muted());
        assert!(inputs.devices[1].read()?[0].muted());

        let inputs = parse_sources(
            br#"[{"name":"bad"},{"index":3,"name":"alsa_input.usb","monitor_source":"","mute":true,"state":"RUNNING"}]"#,
            || Some(Clients::new()),
        )?;
        assert!(inputs.check(Ok(())).is_err());
        assert_eq!(inputs.devices.len(), 1);
        assert!(inputs.capture().clients.is_empty());
        Ok(())
    }
}
