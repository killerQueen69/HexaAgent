use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
pub(crate) type Notify = std::sync::Arc<dyn Fn(WatchEvent) + Send + Sync>;

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchEvent {
    Changed,
    Playback,
    Topology,
    Ready,
    Failed,
    PowerReady,
    PowerLost,
    Suspended,
    Resumed,
    #[cfg(not(windows))]
    SessionEnding,
    #[cfg(windows)]
    LoggedOut,
    SessionLocked,
    SessionUnlocked,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Output {
    pub volume: Option<u32>,
    pub muted: Option<bool>,
}

pub(crate) fn volume_percent(scalar: f32) -> Option<u32> {
    scalar
        .is_finite()
        .then(|| (scalar.clamp(0.0, 1.0) * 100.0).round() as u32)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum OutputCommand {
    Volume(f32),
    Mute(bool),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Capture {
    pub clients: BTreeSet<Option<String>>,
    pub complete: bool,
}

impl Capture {
    pub fn in_use(&self) -> Option<bool> {
        if self.clients.is_empty() {
            self.complete.then_some(false)
        } else {
            Some(true)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Control {
    pub selector: u32,
    pub element: u32,
    pub value: f32,
    pub mute_flag: bool,
}
impl Control {
    pub fn muted(&self) -> bool {
        if self.mute_flag {
            self.value != 0.0
        } else {
            self.value == 0.0
        }
    }
    pub fn target(&self, muted: bool) -> Self {
        let mut c = self.clone();
        c.value = if self.mute_flag {
            if muted { 1.0 } else { 0.0 }
        } else if muted {
            0.0
        } else if self.value > 0.0 {
            self.value
        } else {
            0.75
        };
        c
    }
}
pub type Snapshot = Vec<Control>;
pub trait Input {
    fn id(&self) -> &str;
    fn read(&self) -> Result<Snapshot>;
    fn write(&self, control: &Control) -> Result<()>;
    fn capture_clients(&self) -> Option<&[Option<String>]>;
}
#[derive(Default)]
pub struct Inputs {
    pub devices: Vec<Box<dyn Input>>,
    errors: Vec<anyhow::Error>,
}
impl Inputs {
    pub fn add(&mut self, result: Result<Option<impl Input + 'static>>) {
        match result {
            Ok(Some(device)) => self.devices.push(Box::new(device)),
            Ok(None) => {}
            Err(error) => self.errors.push(error),
        }
    }

    pub fn check<T>(&self, result: Result<T>) -> Result<T> {
        if self.errors.is_empty() {
            return result;
        }
        let mut message = self
            .errors
            .iter()
            .map(|error| format!("{error:#}"))
            .collect::<Vec<_>>();
        if let Err(error) = result {
            message.push(format!("{error:#}"));
        }
        anyhow::bail!("{}", message.join("; "));
    }

    pub fn capture(&self) -> Capture {
        let mut capture = Capture {
            complete: self.errors.is_empty(),
            ..Capture::default()
        };
        for device in &self.devices {
            match device.capture_clients() {
                Some(clients) => capture.clients.extend(clients.iter().cloned()),
                None => capture.complete = false,
            }
        }
        capture
    }
}
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::Audio;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::Audio;
#[cfg(target_os = "macos")]
mod macos;
#[allow(unused_imports)]
#[cfg(target_os = "macos")]
pub(crate) use macos::{Audio, Watch, active_output_apps};
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub struct Audio;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
impl Audio {
    pub fn new() -> Result<Self> {
        anyhow::bail!("Only Windows, macOS, and Linux are supported")
    }
    pub fn inputs(&self) -> Result<Inputs> {
        unreachable!()
    }
}
