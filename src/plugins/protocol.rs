//! NDJSON v1 protocol types shared between `hexa-agent` host and sidecar plugins.
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::io::BufRead;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_LINE_BYTES: usize = 256 * 1024;

/// Strict plugin identifier: `^[a-z0-9][a-z0-9_-]{0,31}$`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PluginId(String);

impl PluginId {
    pub fn parse(raw: &str) -> Result<Self> {
        ensure!(
            !raw.is_empty() && raw.len() <= 32,
            "plugin id must be 1..=32 ASCII chars"
        );
        let bytes = raw.as_bytes();
        ensure!(
            bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit(),
            "plugin id must start with [a-z0-9]"
        );
        ensure!(
            bytes.iter().all(|&b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'
            }),
            "plugin id contains invalid character"
        );
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PluginId {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self> {
        Self::parse(&value)
    }
}

impl From<PluginId> for String {
    fn from(value: PluginId) -> Self {
        value.0
    }
}

impl std::fmt::Display for PluginId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    #[default]
    Neutral,
    Ok,
    Warn,
    Error,
    Accent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiButtonKind {
    Primary,
    #[default]
    Secondary,
    Danger,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickerKind {
    #[default]
    Files,
    Folder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaEntityKind {
    Switch,
    Button,
    Sensor,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiDocument {
    #[serde(default)]
    pub hide_host_header: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sticky_top: Vec<UiNode>,
    #[serde(default)]
    pub nodes: Vec<UiNode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiIcon {
    ArrowUp,
    ArrowDown,
    Copy,
    Edit,
    Trash,
    Play,
    Plus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiButton {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub kind: UiButtonKind,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picker: Option<PickerKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<UiIcon>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSegment {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub active: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiToggleItem {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub subtitle: String,
    pub checked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiListItem {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub badge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge_tone: Option<Tone>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge_action_id: Option<String>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub action_id: Option<String>,
    #[serde(default)]
    pub action_label: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<UiButton>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_actions: Vec<UiButton>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSelectOption {
    pub id: String,
    pub label: String,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrayIconState {
    #[default]
    Normal,
    Muted,
    Mixed,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTrayItem {
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_label: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<PluginTrayItem>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub separator: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_open: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiChecklistItem {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub meta: String,
    #[serde(default)]
    pub checked: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiNode {
    Toolbar {
        #[serde(default)]
        segments: Vec<UiSegment>,
        #[serde(default)]
        meta: String,
        #[serde(default)]
        actions: Vec<UiButton>,
    },
    SectionLabel {
        title: String,
    },
    Banner {
        #[serde(default)]
        tone: Tone,
        title: String,
        #[serde(default)]
        detail: String,
        #[serde(default)]
        actions: Vec<UiButton>,
    },
    ToggleGroup {
        #[serde(default)]
        title: String,
        #[serde(default)]
        items: Vec<UiToggleItem>,
    },
    TextInput {
        id: String,
        label: String,
        #[serde(default)]
        value: String,
        #[serde(default)]
        placeholder: String,
        #[serde(default)]
        masked: bool,
        #[serde(default)]
        submit_label: Option<String>,
    },
    PathPicker {
        id: String,
        label: String,
        #[serde(default)]
        value: String,
        #[serde(default)]
        kind: PickerKind,
        #[serde(default)]
        button_label: Option<String>,
    },
    Select {
        id: String,
        label: String,
        #[serde(default)]
        options: Vec<UiSelectOption>,
        #[serde(default)]
        selected: String,
    },
    ButtonRow {
        buttons: Vec<UiButton>,
    },
    Disclosure {
        id: String,
        title: String,
        #[serde(default)]
        meta: String,
        expanded: bool,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    List {
        id: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        header_action: Option<UiButton>,
        #[serde(default)]
        selectable: bool,
        #[serde(default)]
        selected: Option<String>,
        #[serde(default)]
        empty_text: String,
        #[serde(default)]
        empty_detail: String,
        #[serde(default)]
        compact: bool,
        #[serde(default)]
        items: Vec<UiListItem>,
        #[serde(default)]
        footer_left: Vec<UiButton>,
        #[serde(default)]
        footer_right: Vec<UiButton>,
    },
    Checklist {
        id: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        items: Vec<UiChecklistItem>,
    },
    Progress {
        label: String,
        #[serde(default)]
        detail: String,
        fraction: f32,
        #[serde(default)]
        cancel_action_id: Option<String>,
    },
    CopyLink {
        label: String,
        url: String,
    },
    Columns {
        #[serde(default)]
        left: Vec<UiNode>,
        #[serde(default)]
        right: Vec<UiNode>,
        #[serde(default)]
        split_pct: u8,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginNotifyAction {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaEntitySpec {
    pub id: String,
    pub kind: HaEntityKind,
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
}

/// Plugin -> Host NDJSON message (stdout). Unknown fields are ignored by default.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginMessage {
    Ready {
        protocol: u32,
        #[serde(default)]
        status: String,
    },
    Status {
        badge: String,
        #[serde(default)]
        tone: Tone,
        #[serde(default)]
        detail: String,
    },
    Ui {
        doc: UiDocument,
    },
    Tray {
        #[serde(default)]
        item: Option<PluginTrayItem>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        items: Vec<PluginTrayItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon_state: Option<TrayIconState>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        drop_enabled: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        open_menu: bool,
    },
    Notify {
        id: String,
        title: String,
        #[serde(default)]
        message: String,
        #[serde(default)]
        sound: bool,
        #[serde(default)]
        actions: Vec<PluginNotifyAction>,
    },
    ClipboardSet {
        text: String,
    },
    ClipboardGet {
        req_id: String,
    },
    OpenPath {
        path: String,
    },
    OpenUrl {
        url: String,
    },
    HaRegister {
        #[serde(default)]
        entities: Vec<HaEntitySpec>,
        #[serde(default = "default_true")]
        plugin_switch: bool,
    },
    HaState {
        id: String,
        state: String,
    },
    RegisterHotkey {
        id: String,
        chord: String,
    },
    RecordHotkey {
        id: String,
        #[serde(default)]
        current: String,
        #[serde(default)]
        title: String,
    },
}

/// Host -> Plugin NDJSON message (stdin).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostMessage {
    Init {
        data_dir: String,
        host_version: String,
    },
    Action {
        id: String,
    },
    Toggle {
        id: String,
        value: bool,
    },
    Input {
        id: String,
        value: String,
    },
    Select {
        id: String,
        value: String,
    },
    Checklist {
        id: String,
        selected: Vec<String>,
    },
    PickedPaths {
        id: String,
        paths: Vec<String>,
    },
    Drop {
        paths: Vec<String>,
    },
    TrayDrop {
        paths: Vec<String>,
    },
    Share {
        paths: Vec<String>,
    },
    NotifyAction {
        id: String,
        action_id: String,
    },
    ClipboardValue {
        req_id: String,
        text: String,
    },
    HaCommand {
        id: String,
        payload: String,
    },
    HaConfig {
        url: String,
        token: String,
    },
    HotkeyPressed {
        id: String,
    },
    HotkeyResult {
        id: String,
        ok: bool,
        #[serde(default)]
        error: String,
    },
    HotkeyRecorded {
        id: String,
        chord: String,
    },
    Shutdown,
}

/// Read one `\n`-terminated line up to `max_bytes`. Returns `Ok(None)` on clean EOF.
/// If a line exceeds `max_bytes`, drains to the next newline and returns an error.
pub fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let mut exceeded = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() && !exceeded {
                return Ok(None);
            }
            break;
        }
        let (consume, found_newline) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (available.len(), false),
        };
        if !exceeded {
            if buf.len() + consume > max_bytes {
                exceeded = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&available[..consume]);
            }
        }
        reader.consume(consume);
        if found_newline {
            break;
        }
    }
    if exceeded {
        bail!("NDJSON line exceeded {max_bytes} byte limit");
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    Ok(Some(String::from_utf8(buf)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn plugin_id_validation() {
        assert!(PluginId::parse("localsend").is_ok());
        assert!(PluginId::parse("auto_flow-2").is_ok());
        assert!(PluginId::parse("").is_err());
        assert!(PluginId::parse("-bad").is_err());
        assert!(PluginId::parse("../escape").is_err());
        assert!(PluginId::parse("Upper").is_err());
        assert!(PluginId::parse(&"a".repeat(33)).is_err());
    }

    #[test]
    fn ndjson_roundtrip_and_unknown_fields() {
        let raw =
            r#"{"type":"ready","protocol":1,"status":"Listening :53317","future_field":true}"#;
        let msg: PluginMessage = serde_json::from_str(raw).unwrap();
        assert_eq!(
            msg,
            PluginMessage::Ready {
                protocol: 1,
                status: "Listening :53317".into()
            }
        );

        let host = HostMessage::Checklist {
            id: "incoming_files".into(),
            selected: vec!["f1".into(), "f3".into()],
        };
        let encoded = serde_json::to_string(&host).unwrap();
        let decoded: HostMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, host);
    }

    #[test]
    fn tray_select_and_badge_tone_roundtrip() {
        let tray_msg = PluginMessage::Tray {
            item: Some(PluginTrayItem {
                label: "HexaFlow".into(),
                right_label: Some("\u{23F8}\u{FE0E}".into()),
                enabled: true,
                action_id: Some("tray_toggle_pause".into()),
                children: Vec::new(),
                separator: false,
                keep_open: false,
            }),
            items: Vec::new(),
            icon_state: None,
            drop_enabled: false,
            open_menu: false,
        };
        let encoded = serde_json::to_string(&tray_msg).unwrap();
        let decoded: PluginMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, tray_msg);

        let clear_msg: PluginMessage = serde_json::from_str(r#"{"type":"tray"}"#).unwrap();
        assert_eq!(
            clear_msg,
            PluginMessage::Tray {
                item: None,
                items: Vec::new(),
                icon_state: None,
                drop_enabled: false,
                open_menu: false,
            }
        );

        let drop_msg = HostMessage::TrayDrop {
            paths: vec!["/tmp/a.txt".into()],
        };
        let drop_enc = serde_json::to_string(&drop_msg).unwrap();
        assert_eq!(
            serde_json::from_str::<HostMessage>(&drop_enc).unwrap(),
            drop_msg
        );

        let doc = UiDocument {
            hide_host_header: false,
            sticky_top: Vec::new(),
            nodes: vec![
                UiNode::Select {
                    id: "scope".into(),
                    label: "Folder".into(),
                    options: vec![
                        UiSelectOption {
                            id: "all".into(),
                            label: "All folders".into(),
                        },
                        UiSelectOption {
                            id: "dl".into(),
                            label: "Downloads".into(),
                        },
                    ],
                    selected: "dl".into(),
                },
                UiNode::List {
                    id: "rules".into(),
                    title: "Rules".into(),
                    header_action: None,
                    selectable: true,
                    selected: Some("r1".into()),
                    empty_text: String::new(),
                    empty_detail: String::new(),
                    compact: false,
                    items: vec![UiListItem {
                        id: "r1".into(),
                        title: "Books".into(),
                        subtitle: "PDF >= 80 pages".into(),
                        badge: Some("Active".into()),
                        badge_tone: Some(Tone::Ok),
                        badge_action_id: Some("toggle:r1".into()),
                        favorite: false,
                        action_id: None,
                        action_label: None,
                        actions: vec![UiButton {
                            id: "edit:r1".into(),
                            label: String::new(),
                            kind: UiButtonKind::Secondary,
                            disabled: false,
                            picker: None,
                            icon: Some(UiIcon::Edit),
                        }],
                        context_actions: vec![UiButton {
                            id: "del:r1".into(),
                            label: "Delete".into(),
                            kind: UiButtonKind::Danger,
                            disabled: false,
                            picker: None,
                            icon: Some(UiIcon::Trash),
                        }],
                    }],
                    footer_left: Vec::new(),
                    footer_right: Vec::new(),
                },
            ],
        };
        let doc_raw = serde_json::to_string(&doc).unwrap();
        let doc_back: UiDocument = serde_json::from_str(&doc_raw).unwrap();
        assert_eq!(doc_back, doc);
    }

    #[test]
    fn bounded_line_enforces_limit_and_recovers() {
        let mut data = vec![b'x'; 64];
        data.push(b'\n');
        data.extend_from_slice(b"ok\n");
        let mut cursor = Cursor::new(data);
        assert!(read_bounded_line(&mut cursor, 32).is_err());
        assert_eq!(
            read_bounded_line(&mut cursor, 32).unwrap().as_deref(),
            Some("ok")
        );
        assert_eq!(read_bounded_line(&mut cursor, 32).unwrap(), None);
    }
}
