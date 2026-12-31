//! Opt-in custom commands (scripts, executables, key combos, and URL triggers) for Home Assistant.
use super::{Message, Q, RETAINED, apply_category, is_fresh_request_id, mqtt_device, mqtt_origin};
use crate::{
    logging::log,
    mqtt_config::{Config, CustomCommand, Entity},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use rumqttc::{Client, Publish, PublishOptions};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::BTreeSet,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime},
};

pub(super) const MAX_PAYLOAD_BYTES: usize = 256;
const COMMAND_TEMPLATE: &str =
    r#"{{ {"command": value, "id": (as_timestamp(now()) * 1000000) | int} | to_json }}"#;
const DEFAULT_TIMEOUT_SECS: u32 = 30;
const COOLDOWN: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CustomCommandRequest {
    pub(crate) command: String,
    pub(crate) id: u64,
}

impl CustomCommandRequest {
    fn parse(message: &Publish, cfg: &Config, now: SystemTime, last_id: u64) -> Option<Self> {
        if message.retain || message.payload.len() > MAX_PAYLOAD_BYTES {
            return None;
        }
        if !cfg.custom_commands_enabled() {
            return None;
        }
        let request: Self = serde_json::from_slice(&message.payload).ok()?;
        if !is_fresh_request_id(request.id, last_id, now) {
            return None;
        }
        cfg.custom_commands
            .iter()
            .any(|cmd| cmd.enabled && cmd.id == request.command)
            .then_some(request)
    }
}

pub(super) struct CustomCommands {
    pub(super) command_topic: String,
    result_topic: String,
    pub(super) subscribed: bool,
    pending: bool,
    last_id: u64,
    cooldown: Option<Instant>,
    discovered_ids: BTreeSet<String>,
}

impl CustomCommands {
    pub(super) fn new(base: &str) -> Self {
        Self {
            command_topic: format!("{base}/commands/set"),
            result_topic: format!("{base}/commands/result"),
            subscribed: false,
            pending: false,
            last_id: 0,
            cooldown: None,
            discovered_ids: BTreeSet::new(),
        }
    }

    pub(super) fn enabled(cfg: &Config) -> bool {
        cfg.custom_commands_enabled()
    }

    pub(super) fn discover(
        &mut self,
        client: &Client,
        cfg: &Config,
        availability: &str,
    ) -> Result<()> {
        let messages = self.discovery_messages(cfg, availability);
        for (topic, payload) in messages {
            client.try_publish(topic, payload, RETAINED)?;
        }
        Ok(())
    }

    fn discovery_messages(&mut self, cfg: &Config, availability: &str) -> Vec<(String, String)> {
        let node = &cfg.node;
        let device = mqtt_device(cfg);
        let origin = mqtt_origin();
        let active = Self::enabled(cfg) && self.subscribed;
        let mut messages = Vec::new();
        let mut current_ids = BTreeSet::new();

        for cmd in &cfg.custom_commands {
            let topic = format!(
                "homeassistant/button/hexa_agent_{node}_cmd_{}/config",
                cmd.id
            );
            if active && cmd.enabled {
                current_ids.insert(cmd.id.clone());
                let mut config = json!({
                    "name": cmd.name.trim(),
                    "icon": cmd.default_icon(),
                    "device": device,
                    "origin": origin,
                    "unique_id": format!("hexa_agent_{node}_cmd_{}", cmd.id),
                    "default_entity_id": format!("button.{node}_cmd_{}", cmd.id),
                    "command_topic": self.command_topic,
                    "command_template": COMMAND_TEMPLATE,
                    "payload_press": cmd.id,
                    "availability_topic": availability,
                    "retain": false,
                    "qos": 0,
                });
                apply_category(&mut config, Entity::CustomCommands.ha_category());
                let payload = config.to_string();
                messages.push((topic, payload));
            } else {
                messages.push((topic, String::new()));
            }
        }

        for old_id in &self.discovered_ids {
            if !current_ids.contains(old_id)
                && !cfg.custom_commands.iter().any(|cmd| cmd.id == *old_id)
            {
                messages.push((
                    format!("homeassistant/button/hexa_agent_{node}_cmd_{old_id}/config"),
                    String::new(),
                ));
            }
        }
        self.discovered_ids = current_ids;
        messages
    }

    pub(super) fn start(
        &mut self,
        message: &Publish,
        cfg: &Config,
        path: &Path,
        client: &Client,
        generation: u64,
        tx: &mpsc::Sender<Message>,
    ) {
        let Some(request) =
            CustomCommandRequest::parse(message, cfg, SystemTime::now(), self.last_id)
        else {
            return;
        };
        let Some(spec) = cfg
            .custom_commands
            .iter()
            .find(|cmd| cmd.enabled && cmd.id == request.command)
            .cloned()
        else {
            return;
        };
        self.last_id = request.id;
        let now = Instant::now();
        if self.pending || self.cooldown.is_some_and(|until| now < until) {
            self.publish_result(client, path, &request, "busy");
            return;
        }
        let tx = tx.clone();
        let req_clone = request.clone();
        match thread::Builder::new()
            .name("custom-command".into())
            .spawn(move || {
                let result = execute(&spec);
                let _ = tx.send(Message::CustomCommandResult(generation, req_clone, result));
            }) {
            Ok(_) => {
                self.pending = true;
                self.cooldown = Some(now + COOLDOWN);
            }
            Err(error) => {
                log(
                    path,
                    &format!(
                        "Could not start custom command '{}': {error}",
                        request.command
                    ),
                );
                self.publish_result(client, path, &request, "failed");
            }
        }
    }

    pub(super) fn finish(
        &mut self,
        path: &Path,
        client: Option<&Client>,
        request: CustomCommandRequest,
        result: Result<()>,
    ) {
        self.pending = false;
        let status = match result {
            Ok(()) => "accepted",
            Err(error) => {
                log(
                    path,
                    &format!("Custom command '{}' failed: {error:#}", request.command),
                );
                "failed"
            }
        };
        if let Some(client) = client {
            self.publish_result(client, path, &request, status);
        }
    }

    fn publish_result(
        &self,
        client: &Client,
        path: &Path,
        request: &CustomCommandRequest,
        status: &str,
    ) {
        let payload = json!({
            "command": request.command,
            "id": request.id,
            "status": status,
        });
        if let Err(error) = client.try_publish(
            &self.result_topic,
            payload.to_string(),
            PublishOptions::new(Q),
        ) {
            log(
                path,
                &format!("MQTT custom command result failed to queue: {error:#}"),
            );
        }
    }
}

pub(crate) fn execute(cmd: &CustomCommand) -> Result<()> {
    cmd.validate()?;
    if let Some(raw_url) = &cmd.url {
        return open_url(raw_url);
    }
    if let Some(keys) = &cmd.keys {
        return send_keys(keys);
    }
    if let Some(program) = &cmd.program {
        let timeout =
            Duration::from_secs(u64::from(cmd.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS)));
        return run_program(program, &cmd.args, cmd.working_dir.as_deref(), timeout);
    }
    bail!("Custom command '{}' has no configured action", cmd.id)
}

fn run_program(
    program: &str,
    args: &[String],
    working_dir: Option<&Path>,
    timeout: Duration,
) -> Result<()> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = working_dir {
        command.current_dir(dir);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("starting program '{program}'"))?;
    let started = Instant::now();
    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("waiting for '{program}'"))?
        {
            ensure!(
                status.success(),
                "Program '{program}' exited with status {status}"
            );
            return Ok(());
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Program '{program}' timed out after {}s", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

pub(crate) fn open_url(raw: &str) -> Result<()> {
    let parsed = url::Url::parse(raw).context("Invalid URL")?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "Only http and https URLs are permitted"
    );
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("/usr/bin/open")
            .args(["--", parsed.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("Could not run /usr/bin/open")?;
        ensure!(status.success(), "open exited with {status}");
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let status = Command::new("xdg-open")
            .arg(parsed.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("Could not run xdg-open")?;
        ensure!(status.success(), "xdg-open exited with {status}");
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::{ffi::OsStr, os::windows::ffi::OsStrExt};
        use windows::{
            Win32::{
                Foundation::HWND,
                UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
            },
            core::{PCWSTR, w},
        };
        let wide: Vec<u16> = OsStr::new(parsed.as_str())
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated UTF-16 and `ShellExecuteW` opens the validated URL.
        let result = unsafe {
            ShellExecuteW(
                HWND::default(),
                w!("open"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        ensure!(
            result.0 as usize > 32,
            "Could not open URL via ShellExecuteW"
        );
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = parsed;
        bail!("Opening URLs is not supported on this platform")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeyCombo {
    ctrl: bool,
    shift: bool,
    alt: bool,
    meta: bool,
    key: KeyToken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyToken {
    Letter(char),
    Digit(char),
    Function(u8),
    Space,
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
}

pub(crate) fn validate_key_combo(raw: &str) -> Result<()> {
    parse_key_combo(raw).map(|_| ())
}

fn parse_key_combo(raw: &str) -> Result<KeyCombo> {
    let mut ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut meta = false;
    let mut key: Option<KeyToken> = None;

    for part in raw.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        let lower = part.to_ascii_lowercase();
        match lower.as_str() {
            "ctrl" | "control" => ctrl = true,
            "shift" => shift = true,
            "alt" | "option" | "opt" => alt = true,
            "cmd" | "command" | "meta" | "super" | "win" | "windows" => meta = true,
            other => {
                ensure!(
                    key.is_none(),
                    "Key combo '{raw}' specifies more than one key"
                );
                key = Some(parse_key_token(other)?);
            }
        }
    }
    let key = key.ok_or_else(|| anyhow!("Key combo '{raw}' must include a non-modifier key"))?;
    Ok(KeyCombo {
        ctrl,
        shift,
        alt,
        meta,
        key,
    })
}

fn parse_key_token(token: &str) -> Result<KeyToken> {
    if token.len() == 1 {
        let ch = token.chars().next().unwrap();
        if ch.is_ascii_alphabetic() {
            return Ok(KeyToken::Letter(ch.to_ascii_lowercase()));
        }
        if ch.is_ascii_digit() {
            return Ok(KeyToken::Digit(ch));
        }
    }
    if let Some(num) = token.strip_prefix('f')
        && let Ok(n) = num.parse::<u8>()
        && (1..=12).contains(&n)
    {
        return Ok(KeyToken::Function(n));
    }
    match token {
        "space" => Ok(KeyToken::Space),
        "enter" | "return" => Ok(KeyToken::Enter),
        "tab" => Ok(KeyToken::Tab),
        "esc" | "escape" => Ok(KeyToken::Escape),
        "backspace" | "bksp" => Ok(KeyToken::Backspace),
        "delete" | "del" => Ok(KeyToken::Delete),
        "up" => Ok(KeyToken::Up),
        "down" => Ok(KeyToken::Down),
        "left" => Ok(KeyToken::Left),
        "right" => Ok(KeyToken::Right),
        "home" => Ok(KeyToken::Home),
        "end" => Ok(KeyToken::End),
        "pageup" | "pgup" => Ok(KeyToken::PageUp),
        "pagedown" | "pgdn" => Ok(KeyToken::PageDown),
        _ => bail!("Unsupported key token '{token}'"),
    }
}

#[cfg(target_os = "macos")]
fn send_keys(raw: &str) -> Result<()> {
    use objc2_core_graphics::{CGEvent, CGEventFlags, CGEventTapLocation};

    let combo = parse_key_combo(raw)?;
    let keycode = macos_keycode(combo.key);
    let mut flags = CGEventFlags::empty();
    if combo.ctrl {
        flags |= CGEventFlags::MaskControl;
    }
    if combo.shift {
        flags |= CGEventFlags::MaskShift;
    }
    if combo.alt {
        flags |= CGEventFlags::MaskAlternate;
    }
    if combo.meta {
        flags |= CGEventFlags::MaskCommand;
    }
    let down = CGEvent::new_keyboard_event(None, keycode, true)
        .context("Could not create key-down CGEvent")?;
    let up = CGEvent::new_keyboard_event(None, keycode, false)
        .context("Could not create key-up CGEvent")?;
    CGEvent::set_flags(Some(&down), flags);
    CGEvent::set_flags(Some(&up), flags);
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&down));
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&up));
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_keycode(key: KeyToken) -> u16 {
    match key {
        KeyToken::Letter('a') => 0,
        KeyToken::Letter('s') => 1,
        KeyToken::Letter('d') => 2,
        KeyToken::Letter('f') => 3,
        KeyToken::Letter('h') => 4,
        KeyToken::Letter('g') => 5,
        KeyToken::Letter('z') => 6,
        KeyToken::Letter('x') => 7,
        KeyToken::Letter('c') => 8,
        KeyToken::Letter('v') => 9,
        KeyToken::Letter('b') => 11,
        KeyToken::Letter('q') => 12,
        KeyToken::Letter('w') => 13,
        KeyToken::Letter('e') => 14,
        KeyToken::Letter('r') => 15,
        KeyToken::Letter('y') => 16,
        KeyToken::Letter('t') => 17,
        KeyToken::Digit('1') => 18,
        KeyToken::Digit('2') => 19,
        KeyToken::Digit('3') => 20,
        KeyToken::Digit('4') => 21,
        KeyToken::Digit('6') => 22,
        KeyToken::Digit('5') => 23,
        KeyToken::Digit('9') => 25,
        KeyToken::Digit('7') => 26,
        KeyToken::Digit('8') => 28,
        KeyToken::Digit('0') => 29,
        KeyToken::Letter('o') => 31,
        KeyToken::Letter('u') => 32,
        KeyToken::Letter('i') => 34,
        KeyToken::Letter('p') => 35,
        KeyToken::Enter => 36,
        KeyToken::Letter('l') => 37,
        KeyToken::Letter('j') => 38,
        KeyToken::Letter('k') => 40,
        KeyToken::Letter('n') => 45,
        KeyToken::Letter('m') => 46,
        KeyToken::Tab => 48,
        KeyToken::Space => 49,
        KeyToken::Backspace => 51,
        KeyToken::Escape => 53,
        KeyToken::Function(1) => 122,
        KeyToken::Function(2) => 120,
        KeyToken::Function(3) => 99,
        KeyToken::Function(4) => 118,
        KeyToken::Function(5) => 96,
        KeyToken::Function(6) => 97,
        KeyToken::Function(7) => 98,
        KeyToken::Function(8) => 100,
        KeyToken::Function(9) => 101,
        KeyToken::Function(10) => 109,
        KeyToken::Function(11) => 103,
        KeyToken::Function(12) => 111,
        KeyToken::Home => 115,
        KeyToken::PageUp => 116,
        KeyToken::Delete => 117,
        KeyToken::End => 119,
        KeyToken::PageDown => 121,
        KeyToken::Left => 123,
        KeyToken::Right => 124,
        KeyToken::Down => 125,
        KeyToken::Up => 126,
        _ => 0,
    }
}

#[cfg(windows)]
fn send_keys(raw: &str) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
        VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME, VK_LEFT,
        VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB,
        VK_UP,
    };

    let combo = parse_key_combo(raw)?;
    let main_vk = match combo.key {
        KeyToken::Letter(ch) => VIRTUAL_KEY(ch.to_ascii_uppercase() as u16),
        KeyToken::Digit(ch) => VIRTUAL_KEY(ch as u16),
        KeyToken::Function(n) => VIRTUAL_KEY(VK_F1.0 + u16::from(n - 1)),
        KeyToken::Space => VK_SPACE,
        KeyToken::Enter => VK_RETURN,
        KeyToken::Tab => VK_TAB,
        KeyToken::Escape => VK_ESCAPE,
        KeyToken::Backspace => VK_BACK,
        KeyToken::Delete => VK_DELETE,
        KeyToken::Up => VK_UP,
        KeyToken::Down => VK_DOWN,
        KeyToken::Left => VK_LEFT,
        KeyToken::Right => VK_RIGHT,
        KeyToken::Home => VK_HOME,
        KeyToken::End => VK_END,
        KeyToken::PageUp => VK_PRIOR,
        KeyToken::PageDown => VK_NEXT,
    };
    let mut mods = Vec::new();
    if combo.ctrl {
        mods.push(VK_CONTROL);
    }
    if combo.shift {
        mods.push(VK_SHIFT);
    }
    if combo.alt {
        mods.push(VK_MENU);
    }
    if combo.meta {
        mods.push(VK_LWIN);
    }

    let make = |vk: VIRTUAL_KEY, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                ..Default::default()
            },
        },
    };
    let mut inputs = Vec::with_capacity(mods.len() * 2 + 2);
    for &m in &mods {
        inputs.push(make(m, false));
    }
    inputs.push(make(main_vk, false));
    inputs.push(make(main_vk, true));
    for &m in mods.iter().rev() {
        inputs.push(make(m, true));
    }
    // SAFETY: `inputs` is a valid slice of `INPUT` structs sized to `size_of::<INPUT>()`.
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    ensure!(sent as usize == inputs.len(), "Windows SendInput failed");
    Ok(())
}

#[cfg(target_os = "linux")]
fn send_keys(raw: &str) -> Result<()> {
    let combo = parse_key_combo(raw)?;
    let mut parts = Vec::new();
    if combo.ctrl {
        parts.push("ctrl".to_owned());
    }
    if combo.shift {
        parts.push("shift".to_owned());
    }
    if combo.alt {
        parts.push("alt".to_owned());
    }
    if combo.meta {
        parts.push("super".to_owned());
    }
    let key = match combo.key {
        KeyToken::Letter(ch) => ch.to_string(),
        KeyToken::Digit(ch) => ch.to_string(),
        KeyToken::Function(n) => format!("F{n}"),
        KeyToken::Space => "space".into(),
        KeyToken::Enter => "Return".into(),
        KeyToken::Tab => "Tab".into(),
        KeyToken::Escape => "Escape".into(),
        KeyToken::Backspace => "BackSpace".into(),
        KeyToken::Delete => "Delete".into(),
        KeyToken::Up => "Up".into(),
        KeyToken::Down => "Down".into(),
        KeyToken::Left => "Left".into(),
        KeyToken::Right => "Right".into(),
        KeyToken::Home => "Home".into(),
        KeyToken::End => "End".into(),
        KeyToken::PageUp => "Page_Up".into(),
        KeyToken::PageDown => "Page_Down".into(),
    };
    parts.push(key);
    let xdotool_combo = parts.join("+");
    let status = Command::new("timeout")
        .args([
            "--signal=KILL",
            "5s",
            "xdotool",
            "key",
            "--clearmodifiers",
            &xdotool_combo,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("Could not run xdotool (install xdotool for Linux key combos)")?;
    ensure!(status.success(), "xdotool exited with {status}");
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn send_keys(_raw: &str) -> Result<()> {
    bail!("Sending key combos is not supported on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumqttc::QoS;
    use std::time::UNIX_EPOCH;

    fn sample_cmd(id: &str) -> CustomCommand {
        CustomCommand {
            id: id.into(),
            name: "Open HA".into(),
            icon: None,
            enabled: true,
            url: Some("https://homeassistant.local:8123".into()),
            program: None,
            args: Vec::new(),
            working_dir: None,
            keys: None,
            timeout_secs: None,
        }
    }

    #[test]
    fn custom_command_requires_opt_in_allowlist_and_fresh_nonretained_request() {
        let id = 40_000_000;
        let issued = UNIX_EPOCH + Duration::from_micros(id);
        let payload = json!({"command": "open_ha", "id": id}).to_string();
        let mut message = Publish::new("hexa-agent/pc/commands/set", QoS::AtMostOnce, payload);

        let mut cfg = Config::default();
        // Empty allowlist rejects everything.
        assert!(CustomCommandRequest::parse(&message, &cfg, issued, 0).is_none());

        cfg.custom_commands.push(sample_cmd("open_ha"));
        assert!(CustomCommandRequest::parse(&message, &cfg, issued, 0).is_some());
        // Duplicate / replay rejected.
        assert!(CustomCommandRequest::parse(&message, &cfg, issued, id).is_none());
        // Expired or future-dated rejected.
        assert!(
            CustomCommandRequest::parse(&message, &cfg, issued + Duration::from_secs(11), 0)
                .is_none()
        );
        assert!(
            CustomCommandRequest::parse(&message, &cfg, issued - Duration::from_secs(3), 0)
                .is_none()
        );
        // Unknown command rejected even when allowlist is active.
        let unknown = Publish::new(
            "hexa-agent/pc/commands/set",
            QoS::AtMostOnce,
            json!({"command": "rm_rf", "id": id}).to_string(),
        );
        assert!(CustomCommandRequest::parse(&unknown, &cfg, issued, 0).is_none());
        // Retained delivery rejected.
        message.retain = true;
        assert!(CustomCommandRequest::parse(&message, &cfg, issued, 0).is_none());
    }

    #[test]
    fn discovery_publishes_enabled_buttons_and_clears_removed_ones() {
        let mut commands = CustomCommands::new("hexa-agent/mac");
        commands.subscribed = true;
        let mut cfg = Config {
            node: "mac".into(),
            custom_commands: vec![sample_cmd("open_ha")],
            ..Config::default()
        };
        let msgs: std::collections::HashMap<_, _> = commands
            .discovery_messages(&cfg, "hexa-agent/mac/availability")
            .into_iter()
            .collect();
        let btn: serde_json::Value =
            serde_json::from_str(&msgs["homeassistant/button/hexa_agent_mac_cmd_open_ha/config"])
                .unwrap();
        assert_eq!(btn["name"], "Open HA");
        assert_eq!(btn["icon"], "mdi:open-in-new");
        assert_eq!(btn["payload_press"], "open_ha");

        cfg.custom_commands.clear();
        let cleared: std::collections::HashMap<_, _> = commands
            .discovery_messages(&cfg, "hexa-agent/mac/availability")
            .into_iter()
            .collect();
        assert!(cleared["homeassistant/button/hexa_agent_mac_cmd_open_ha/config"].is_empty());
    }

    #[test]
    fn parses_key_combos_and_rejects_invalid_inputs() {
        let combo = parse_key_combo("Ctrl+Shift+F9").unwrap();
        assert!(combo.ctrl && combo.shift && !combo.alt && !combo.meta);
        assert_eq!(combo.key, KeyToken::Function(9));

        let mac = parse_key_combo("Cmd+Option+Space").unwrap();
        assert!(mac.meta && mac.alt && mac.key == KeyToken::Space);

        assert!(parse_key_combo("Ctrl+Shift").is_err());
        assert!(parse_key_combo("Ctrl+A+B").is_err());
        assert!(parse_key_combo("Ctrl+BogusKey").is_err());
    }
}
