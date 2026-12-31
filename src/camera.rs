//! Read-only camera use detection.
use crate::{agent::Message, audio::Capture};
#[cfg(any(target_os = "macos", windows))]
use anyhow::Result;
use std::{collections::BTreeSet, sync::mpsc};

#[cfg(target_os = "macos")]
mod attribution;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod usage;
#[cfg(windows)]
mod windows;

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_consent_active(start: u64, stop: u64) -> bool {
    start > 0 && (stop == 0 || start > stop)
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_non_packaged_app_name(subkey: &str) -> Option<String> {
    let normalized = subkey.replace('#', "\\");
    let file = normalized.rsplit('\\').next()?.trim();
    let stem = file
        .strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .or_else(|| {
            let lower = file.to_ascii_lowercase();
            lower
                .ends_with(".exe")
                .then(|| &file[..file.len().saturating_sub(4)])
        })
        .unwrap_or(file)
        .trim();
    (!stem.is_empty()).then(|| stem.to_owned())
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_packaged_app_name(subkey: &str) -> Option<String> {
    let trimmed = subkey.trim();
    let base = match trimmed.rsplit_once('_') {
        Some((head, tail))
            if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            head
        }
        _ => trimmed,
    };
    let name = base.rsplit('.').next().unwrap_or(base).trim();
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_v4l2_video_path(path: &str) -> bool {
    path.strip_prefix("/dev/video")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_pipewire_camera_clients(bytes: &[u8]) -> Option<BTreeSet<Option<String>>> {
    let objects: Vec<serde_json::Value> = serde_json::from_slice(bytes).ok()?;
    let mut clients = BTreeSet::new();
    for obj in objects {
        if obj["type"].as_str() != Some("PipeWire:Interface:Node") {
            continue;
        }
        let info = &obj["info"];
        if info["state"].as_str() != Some("running") {
            continue;
        }
        let props = &info["props"];
        if props["media.class"].as_str() != Some("Stream/Input/Video") {
            continue;
        }
        let name = [
            "application.name",
            "application.process.binary",
            "node.name",
        ]
        .iter()
        .filter_map(|key| props[*key].as_str())
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_owned);
        clients.insert(name);
    }
    Some(clients)
}

pub(crate) fn monitor(tx: mpsc::Sender<Message>) -> impl FnMut() -> Capture {
    #[cfg(target_os = "macos")]
    {
        let mut attribution = attribution::Monitor::new(tx);
        move || {
            let running = usage::in_use();
            let mut clients = attribution.apps(running == Some(true));
            if running == Some(true) && clients.is_empty() {
                clients.insert(None);
            }
            Capture {
                clients,
                complete: running.is_some(),
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = tx;
        move || windows::read()
    }
    #[cfg(target_os = "linux")]
    {
        let _ = tx;
        move || linux::read()
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        let _ = tx;
        Capture::default
    }
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) struct Watch {
    #[cfg(target_os = "macos")]
    inner: usage::Watch,
    #[cfg(windows)]
    _inner: windows::Watch,
}

#[cfg(any(target_os = "macos", windows))]
impl Watch {
    pub(crate) fn new(tx: mpsc::Sender<Message>) -> Result<Self> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self {
                inner: usage::Watch::new(tx)?,
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                _inner: windows::Watch::new(tx)?,
            })
        }
    }

    pub(crate) fn refresh(&mut self) -> Result<()> {
        #[cfg(target_os = "macos")]
        self.inner.refresh()?;
        Ok(())
    }

    pub(crate) fn is_complete(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            true
        }
        #[cfg(windows)]
        {
            self._inner.is_complete()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_consent_active_tracks_start_and_stop_timestamps() {
        assert!(!windows_consent_active(0, 0));
        assert!(!windows_consent_active(0, 100));
        assert!(windows_consent_active(200, 0));
        assert!(windows_consent_active(200, 150));
        assert!(!windows_consent_active(200, 200));
        assert!(!windows_consent_active(200, 250));
    }

    #[test]
    fn windows_camera_app_names_extract_executable_and_package_names() {
        assert_eq!(
            windows_non_packaged_app_name("C:#Program Files#Zoom#bin#Zoom.exe").as_deref(),
            Some("Zoom")
        );
        assert_eq!(
            windows_non_packaged_app_name("C:#Users#me#AppData#obs64.EXE").as_deref(),
            Some("obs64")
        );
        assert_eq!(windows_non_packaged_app_name("").as_deref(), None);

        assert_eq!(
            windows_packaged_app_name("Microsoft.WindowsCamera_8wekyb3d8bbwe").as_deref(),
            Some("WindowsCamera")
        );
        assert_eq!(
            windows_packaged_app_name("MSTeams_8wekyb3d8bbwe").as_deref(),
            Some("MSTeams")
        );
        assert_eq!(
            windows_packaged_app_name("5319275A.WhatsAppDesktop_cv1g1gvanyjgm").as_deref(),
            Some("WhatsAppDesktop")
        );
        assert_eq!(windows_packaged_app_name("").as_deref(), None);
    }

    #[test]
    fn linux_pipewire_and_v4l2_camera_parsing() {
        assert!(is_v4l2_video_path("/dev/video0"));
        assert!(is_v4l2_video_path("/dev/video12"));
        assert!(!is_v4l2_video_path("/dev/video"));
        assert!(!is_v4l2_video_path("/dev/video0a"));
        assert!(!is_v4l2_video_path("/dev/snd/pcmC0D0c"));

        let dump = br#"[
            {"type":"PipeWire:Interface:Node","info":{"state":"running","props":{"media.class":"Stream/Input/Video","application.name":"Firefox"}}},
            {"type":"PipeWire:Interface:Node","info":{"state":"suspended","props":{"media.class":"Stream/Input/Video","application.name":"IdleApp"}}},
            {"type":"PipeWire:Interface:Node","info":{"state":"running","props":{"media.class":"Stream/Input/Audio","application.name":"Discord"}}},
            {"type":"PipeWire:Interface:Node","info":{"state":"running","props":{"media.class":"Stream/Input/Video","application.process.binary":"obs"}}}
        ]"#;
        let clients = parse_pipewire_camera_clients(dump).unwrap();
        assert_eq!(
            clients,
            BTreeSet::from([Some("Firefox".into()), Some("obs".into())])
        );
        assert_eq!(parse_pipewire_camera_clients(b"[]"), Some(BTreeSet::new()));
        assert_eq!(parse_pipewire_camera_clients(b"not-json"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_camera_read_and_watch_start_and_drop_cleanly() -> Result<()> {
        let _capture = windows::read();
        let (tx, _rx) = mpsc::channel();
        let watch = Watch::new(tx)?;
        drop(watch);
        Ok(())
    }
}
