use super::{
    super::mic_icon, LocalAction, LocalNotification, MAX_STACKED_NOTIFICATIONS, NotificationStack,
};
use crate::{
    agent::{InboundNotification, NotificationActionEvent},
    logging::log,
    worker_permit::WorkerPermit,
};
use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, atomic::AtomicUsize},
};

const MAX_NOTIFY_WORKERS: usize = 8;
static ACTIVE_NOTIFY_WORKERS: AtomicUsize = AtomicUsize::new(0);

type ActionCallback = Arc<dyn Fn(NotificationActionEvent) + Send + Sync>;
type LocalActionCallback = Arc<dyn Fn(LocalAction) + Send + Sync>;

pub struct Notifications {
    tag_ids: Arc<Mutex<HashMap<&'static str, u32>>>,
    stacked_ids: Arc<Mutex<NotificationStack<u32>>>,
    config: PathBuf,
    action_handler: Arc<Mutex<Option<ActionCallback>>>,
    local_action_handler: Arc<Mutex<Option<LocalActionCallback>>>,
}

impl Notifications {
    pub fn new(path: &Path) -> Result<Self> {
        Ok(Self {
            tag_ids: Arc::new(Mutex::new(HashMap::new())),
            stacked_ids: Arc::new(Mutex::new(NotificationStack::new(
                MAX_STACKED_NOTIFICATIONS,
            ))),
            config: path.into(),
            action_handler: Arc::new(Mutex::new(None)),
            local_action_handler: Arc::new(Mutex::new(None)),
        })
    }

    pub fn set_action_handler(&self, handler: ActionCallback) {
        if let Ok(mut guard) = self.action_handler.lock() {
            *guard = Some(handler);
        }
    }

    pub fn set_local_action_handler(&self, handler: LocalActionCallback) {
        if let Ok(mut guard) = self.local_action_handler.lock() {
            *guard = Some(handler);
        }
    }

    pub fn show_local(&self, notification: &LocalNotification) -> Result<()> {
        let icon = mic_icon::notification_png(&self.config, notification.icon)
            .map_err(|error| {
                log(
                    &self.config,
                    &format!("Notification icon failed: {error:#}"),
                )
            })
            .ok();
        let prev_id = match notification.replace_tag {
            Some(tag) => self
                .tag_ids
                .lock()
                .ok()
                .and_then(|map| map.get(tag).copied())
                .unwrap_or(0),
            None => self
                .stacked_ids
                .lock()
                .ok()
                .and_then(|mut stack| stack.take_eviction_slot())
                .unwrap_or(0),
        };

        if let Some(button) = notification.action {
            let Some(permit) =
                WorkerPermit::try_acquire(&ACTIVE_NOTIFY_WORKERS, MAX_NOTIFY_WORKERS)
            else {
                log(
                    &self.config,
                    "Skipped local Linux notification action worker: concurrent limit reached",
                );
                return Ok(());
            };
            let notification = notification.clone();
            let handler = Arc::clone(&self.local_action_handler);
            let tag_ids = Arc::clone(&self.tag_ids);
            let stacked_ids = Arc::clone(&self.stacked_ids);
            let log_path = self.config.clone();
            std::thread::Builder::new()
                .name("linux-local-notify".into())
                .spawn(move || {
                    let _permit = permit;
                    let build_cmd = |with_action: bool| {
                        let mut cmd = Command::new("timeout");
                        let limit = if !with_action {
                            "2s"
                        } else if button.action == LocalAction::CancelShutdown {
                            "10s"
                        } else {
                            "120s"
                        };
                        cmd.args([
                            "--signal=KILL",
                            limit,
                            "notify-send",
                            "--app-name=HexaAgent",
                        ]);
                        if !notification.sound {
                            cmd.arg("--hint=boolean:suppress-sound:true");
                        }
                        if prev_id != 0 {
                            cmd.args(["--replace-id", &prev_id.to_string()]);
                        }
                        if let Some(icon) = &icon {
                            cmd.arg("--icon").arg(icon);
                        }
                        if with_action {
                            cmd.args(["--print-id", "--wait"]);
                            cmd.arg(format!("--action={}={}", button.action.id(), button.title));
                        }
                        cmd.args(["--", notification.title, &notification.message]);
                        cmd
                    };
                    let mut cmd = build_cmd(true);
                    match cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
                        Ok(mut child) => {
                            if let Some(stdout) = child.stdout.take() {
                                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                                    let trimmed = line.trim();
                                    if let Some(action) = LocalAction::from_id(trimmed) {
                                        let cb =
                                            handler.lock().ok().and_then(|guard| guard.clone());
                                        if let Some(cb) = cb {
                                            cb(action);
                                        }
                                    } else if let Ok(new_id) = trimmed.parse::<u32>()
                                        && new_id != 0
                                    {
                                        match notification.replace_tag {
                                            Some(tag) => {
                                                if let Ok(mut map) = tag_ids.lock() {
                                                    map.insert(tag, new_id);
                                                }
                                            }
                                            None => {
                                                if let Ok(mut stack) = stacked_ids.lock() {
                                                    let _ = stack.push(new_id);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            let mut stderr_text = String::new();
                            if let Some(mut stderr) = child.stderr.take() {
                                let _ = stderr.read_to_string(&mut stderr_text);
                            }
                            match child.wait() {
                                Ok(status)
                                    if !status.success()
                                        && (stderr_text.contains("Unknown option")
                                            || stderr_text.contains("unrecognized option")) =>
                                {
                                    match build_cmd(false).output() {
                                        Ok(output)
                                            if !output.status.success()
                                                && output.status.code() != Some(124) =>
                                        {
                                            log(
                                                &log_path,
                                                &format!(
                                                    "notify-send failed ({}): {}",
                                                    output.status,
                                                    String::from_utf8_lossy(&output.stderr).trim()
                                                ),
                                            );
                                        }
                                        Err(error) => {
                                            log(
                                                &log_path,
                                                &format!("Could not run notify-send: {error}"),
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                                Ok(status) if !status.success() && status.code() != Some(124) => {
                                    log(
                                        &log_path,
                                        &format!(
                                            "notify-send failed ({status}): {}",
                                            stderr_text.trim()
                                        ),
                                    );
                                }
                                Err(error) => {
                                    log(
                                        &log_path,
                                        &format!("Could not wait on notify-send: {error}"),
                                    );
                                }
                                _ => {}
                            }
                        }
                        Err(error) => {
                            log(&log_path, &format!("Could not run notify-send: {error}"));
                        }
                    }
                })
                .context("Could not spawn Linux notification worker")?;
            return Ok(());
        }

        let mut command = Command::new("timeout");
        command.args(["--signal=KILL", "1s", "notify-send", "--app-name=HexaAgent"]);
        if !notification.sound {
            command.arg("--hint=boolean:suppress-sound:true");
        }
        command.arg("--print-id");
        if prev_id != 0 {
            command.args(["--replace-id", &prev_id.to_string()]);
        }
        if let Some(icon) = &icon {
            command.arg("--icon").arg(icon);
        }
        let output = command
            .args(["--", notification.title, &notification.message])
            .output()
            .context("Could not run notify-send")?;
        anyhow::ensure!(
            output.status.success(),
            "notify-send failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        if let Ok(new_id) = std::str::from_utf8(&output.stdout)?.trim().parse::<u32>()
            && new_id != 0
        {
            match notification.replace_tag {
                Some(tag) => {
                    if let Ok(mut map) = self.tag_ids.lock() {
                        map.insert(tag, new_id);
                    }
                }
                None => {
                    if let Ok(mut stack) = self.stacked_ids.lock() {
                        let _ = stack.push(new_id);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn show_inbound(&self, notification: &InboundNotification) -> Result<()> {
        let Some(permit) = WorkerPermit::try_acquire(&ACTIVE_NOTIFY_WORKERS, MAX_NOTIFY_WORKERS)
        else {
            log(
                &self.config,
                "Skipped inbound Linux notification: concurrent worker limit reached",
            );
            if let Some(image) = &notification.image_path {
                let _ = std::fs::remove_file(image);
            }
            return Ok(());
        };
        let prev_id = self
            .stacked_ids
            .lock()
            .ok()
            .and_then(|mut stack| stack.take_eviction_slot())
            .unwrap_or(0);
        let notification = notification.clone();
        let handler = Arc::clone(&self.action_handler);
        let stacked_ids = Arc::clone(&self.stacked_ids);
        let log_path = self.config.clone();
        std::thread::Builder::new()
            .name("linux-notify".into())
            .spawn(move || {
                let _permit = permit;
                let body = match &notification.subtitle {
                    Some(sub) if !notification.message.is_empty() => {
                        format!("{sub}\n{}", notification.message)
                    }
                    Some(sub) => sub.clone(),
                    None => notification.message.clone(),
                };
                let has_actions = !notification.actions.is_empty();
                let build_cmd = |modern: bool| {
                    let mut cmd = Command::new("timeout");
                    let limit = if modern && has_actions { "300s" } else { "2s" };
                    cmd.args([
                        "--signal=KILL",
                        limit,
                        "notify-send",
                        "--app-name=HexaAgent",
                    ]);
                    if !notification.sound {
                        cmd.arg("--hint=boolean:suppress-sound:true");
                    }
                    if modern {
                        cmd.arg("--print-id");
                        if prev_id != 0 {
                            cmd.args(["--replace-id", &prev_id.to_string()]);
                        }
                    }
                    if let Some(image) = &notification.image_path {
                        cmd.arg(format!("--hint=string:image-path:{}", image.display()));
                        cmd.arg("--icon").arg(image);
                    }
                    if modern && has_actions {
                        cmd.arg("--wait");
                        for button in &notification.actions {
                            cmd.arg(format!("--action={}={}", button.id, button.title));
                        }
                    }
                    cmd.arg("--").arg(&notification.title);
                    if !body.is_empty() {
                        cmd.arg(&body);
                    }
                    cmd
                };

                let mut cmd = build_cmd(true);
                match cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
                    Ok(mut child) => {
                        if let Some(stdout) = child.stdout.take() {
                            let mut got_id = false;
                            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                if !got_id {
                                    got_id = true;
                                    if let Ok(new_id) = trimmed.parse::<u32>()
                                        && new_id != 0
                                        && let Ok(mut stack) = stacked_ids.lock()
                                    {
                                        let _ = stack.push(new_id);
                                    }
                                } else if has_actions {
                                    let cb = handler.lock().ok().and_then(|guard| guard.clone());
                                    if let Some(cb) = cb {
                                        cb(NotificationActionEvent {
                                            event_type: "action",
                                            notification_id: notification.id.clone(),
                                            action_id: Some(trimmed.to_owned()),
                                            reply: None,
                                        });
                                    }
                                }
                            }
                        }
                        let mut stderr_text = String::new();
                        if let Some(mut stderr) = child.stderr.take() {
                            let _ = stderr.read_to_string(&mut stderr_text);
                        }
                        match child.wait() {
                            Ok(status)
                                if !status.success()
                                    && (stderr_text.contains("Unknown option")
                                        || stderr_text.contains("unrecognized option")) =>
                            {
                                match build_cmd(false).output() {
                                    Ok(output)
                                        if !output.status.success()
                                            && output.status.code() != Some(124) =>
                                    {
                                        log(
                                            &log_path,
                                            &format!(
                                                "Inbound notify-send failed ({}): {}",
                                                output.status,
                                                String::from_utf8_lossy(&output.stderr).trim()
                                            ),
                                        );
                                    }
                                    Err(error) => {
                                        log(
                                            &log_path,
                                            &format!(
                                                "Could not run notify-send for inbound alert: {error}"
                                            ),
                                        );
                                    }
                                    _ => {}
                                }
                            }
                            Ok(status) if !status.success() && status.code() != Some(124) => {
                                log(
                                    &log_path,
                                    &format!(
                                        "Inbound notify-send failed ({status}): {}",
                                        stderr_text.trim()
                                    ),
                                );
                            }
                            Err(error) => {
                                log(
                                    &log_path,
                                    &format!(
                                        "Could not wait on notify-send for inbound alert: {error}"
                                    ),
                                );
                            }
                            _ => {}
                        }
                    }
                    Err(error) => {
                        log(
                            &log_path,
                            &format!("Could not run notify-send for inbound alert: {error}"),
                        );
                    }
                }
                if let Some(image) = &notification.image_path {
                    let _ = std::fs::remove_file(image);
                }
            })
            .context("Could not spawn Linux notification worker")?;
        Ok(())
    }
}
