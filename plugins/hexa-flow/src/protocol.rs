//! HexaAgent NDJSON v1 sidecar protocol types for HexaFlow.
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Write};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_LINE_BYTES: usize = 256 * 1024;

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
    Trash,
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

impl UiButton {
    pub fn secondary(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            kind: UiButtonKind::Secondary,
            disabled: false,
            picker: None,
            icon: None,
        }
    }

    pub fn primary(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            kind: UiButtonKind::Primary,
            disabled: false,
            picker: None,
            icon: None,
        }
    }

    pub fn danger(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            kind: UiButtonKind::Danger,
            disabled: false,
            picker: None,
            icon: None,
        }
    }

    pub fn icon(id: impl Into<String>, icon: UiIcon) -> Self {
        Self {
            id: id.into(),
            label: String::new(),
            kind: UiButtonKind::Secondary,
            disabled: false,
            picker: None,
            icon: Some(icon),
        }
    }

    pub fn with_icon(mut self, icon: UiIcon) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn with_picker(mut self, kind: PickerKind) -> Self {
        self.picker = Some(kind);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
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

impl UiSelectOption {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTrayItem {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_label: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
}

fn default_true() -> bool {
    true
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
}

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
    Shutdown,
}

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

pub fn write_message<W: Write>(writer: &mut W, msg: &PluginMessage) -> Result<()> {
    serde_json::to_writer(&mut *writer, msg)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}
