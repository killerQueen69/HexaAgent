//! Read-only Linux camera usage and app attribution via PipeWire and V4L2 `/proc`.
use super::{Capture, is_v4l2_video_path, parse_pipewire_camera_clients};
use std::{collections::BTreeSet, fs, path::Path, process::Command};

pub(super) fn read() -> Capture {
    let pipewire = read_pipewire();
    let mut clients = BTreeSet::new();
    let pw_ok = if let Some(pw_clients) = pipewire {
        clients.extend(pw_clients);
        true
    } else {
        false
    };
    let proc_ok = collect_v4l2_proc_clients(pw_ok, &mut clients);
    Capture {
        clients,
        complete: pw_ok || proc_ok,
    }
}

fn read_pipewire() -> Option<BTreeSet<Option<String>>> {
    let output = Command::new("timeout")
        .args(["--signal=KILL", "2s", "pw-dump"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_pipewire_camera_clients(&output.stdout)
}

fn collect_v4l2_proc_clients(
    pipewire_active: bool,
    clients: &mut BTreeSet<Option<String>>,
) -> bool {
    // If no video4linux devices exist at all, we know no direct V4L2 camera is open.
    if !has_v4l2_devices() {
        return true;
    }
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let pid_name = entry.file_name();
        let pid_str = pid_name.to_string_lossy();
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let pid_path = entry.path();
        let Ok(fds) = fs::read_dir(pid_path.join("fd")) else {
            continue;
        };
        let mut uses_video = false;
        for fd in fds.flatten() {
            if let Ok(target) = fs::read_link(fd.path())
                && target.to_str().is_some_and(is_v4l2_video_path)
            {
                uses_video = true;
                break;
            }
        }
        if !uses_video {
            continue;
        }
        let comm = read_proc_comm(&pid_path);
        // When PipeWire is running, its daemons proxy V4L2 nodes; PipeWire stream attribution covers clients.
        if pipewire_active
            && comm
                .as_deref()
                .is_some_and(|name| matches!(name, "pipewire" | "wireplumber" | "pipewire-pulse"))
        {
            continue;
        }
        clients.insert(comm);
    }
    true
}

fn has_v4l2_devices() -> bool {
    fs::read_dir("/sys/class/video4linux")
        .ok()
        .is_some_and(|mut entries| entries.next().is_some())
}

fn read_proc_comm(pid_path: &Path) -> Option<String> {
    let comm = fs::read_to_string(pid_path.join("comm")).ok()?;
    let trimmed = comm.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}
