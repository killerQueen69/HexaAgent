//! LocalSend v2.1 wire DTOs and HexaAgent NDJSON v1 plugin protocol types.
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashMap;
use std::net::Ipv4Addr;

pub const LOCALSEND_VERSION: &str = "2.1";
pub const MULTICAST_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 167);
pub const DEFAULT_PORT: u16 = 53317;
pub const HOST_PROTOCOL_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// LocalSend v2.1 DTOs
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceType {
    Mobile,
    Desktop,
    Web,
    Headless,
    Server,
}

impl DeviceType {
    pub fn as_v2_str(self) -> &'static str {
        match self {
            Self::Mobile => "mobile",
            Self::Desktop => "desktop",
            Self::Web => "web",
            Self::Headless => "headless",
            Self::Server => "server",
        }
    }
}

mod device_type_v2 {
    use super::DeviceType;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &Option<DeviceType>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(dt) => s.serialize_str(dt.as_v2_str()),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<DeviceType>, D::Error> {
        let raw = Option::<String>::deserialize(d)?;
        Ok(raw.map(|v| match v.to_lowercase().as_str() {
            "mobile" => DeviceType::Mobile,
            "desktop" => DeviceType::Desktop,
            "web" => DeviceType::Web,
            "headless" => DeviceType::Headless,
            "server" => DeviceType::Server,
            _ => DeviceType::Desktop,
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolType {
    Http,
    Https,
}

impl ProtocolType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }
}

impl Serialize for ProtocolType {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ProtocolType {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = String::deserialize(d)?;
        match v.to_lowercase().as_str() {
            "http" => Ok(Self::Http),
            "https" => Ok(Self::Https),
            _ => Err(serde::de::Error::unknown_variant(&v, &["http", "https"])),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MulticastDto {
    pub alias: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    #[serde(
        default,
        with = "device_type_v2",
        skip_serializing_if = "Option::is_none"
    )]
    pub device_type: Option<DeviceType>,
    pub fingerprint: String,
    pub port: u16,
    pub protocol: ProtocolType,
    #[serde(default)]
    pub download: bool,
    #[serde(default)]
    pub announce: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterDto {
    pub alias: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    #[serde(
        default,
        with = "device_type_v2",
        skip_serializing_if = "Option::is_none"
    )]
    pub device_type: Option<DeviceType>,
    pub fingerprint: String,
    pub port: u16,
    pub protocol: ProtocolType,
    #[serde(default)]
    pub download: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfoDto {
    pub alias: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    #[serde(
        default,
        with = "device_type_v2",
        skip_serializing_if = "Option::is_none"
    )]
    pub device_type: Option<DeviceType>,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub download: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accessed: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDto {
    pub id: String,
    pub file_name: String,
    pub size: u64,
    pub file_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<FileMetadata>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareUploadRequest {
    pub info: RegisterDto,
    pub files: HashMap<String, FileDto>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareUploadResponse {
    pub session_id: String,
    pub files: HashMap<String, String>,
}

// ---------------------------------------------------------------------------
// HexaAgent NDJSON v1 Plugin Protocol
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Neutral,
    Ok,
    Warn,
    Error,
    Accent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UiButtonKind {
    Primary,
    Secondary,
    Danger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PickerKind {
    Files,
    Folder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum HaEntityKind {
    Switch,
    Button,
    Sensor,
}

#[derive(Clone, Debug, Serialize)]
pub struct UiDocument {
    pub nodes: Vec<UiNode>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UiButton {
    pub id: String,
    pub label: String,
    pub kind: UiButtonKind,
    pub disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picker: Option<PickerKind>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UiSegment {
    pub id: String,
    pub label: String,
    pub active: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct UiToggleItem {
    pub id: String,
    pub label: String,
    pub subtitle: String,
    pub checked: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct UiListItem {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub favorite: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_label: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<UiButton>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UiChecklistItem {
    pub id: String,
    pub label: String,
    pub meta: String,
    pub checked: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiNode {
    Toolbar {
        segments: Vec<UiSegment>,
        meta: String,
        actions: Vec<UiButton>,
    },
    SectionLabel {
        title: String,
    },
    Banner {
        tone: Tone,
        title: String,
        detail: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        actions: Vec<UiButton>,
    },
    ToggleGroup {
        title: String,
        items: Vec<UiToggleItem>,
    },
    TextInput {
        id: String,
        label: String,
        value: String,
        placeholder: String,
        masked: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        submit_label: Option<String>,
    },
    PathPicker {
        id: String,
        label: String,
        value: String,
        kind: PickerKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        button_label: Option<String>,
    },
    Disclosure {
        id: String,
        title: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        meta: String,
        expanded: bool,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        children: Vec<UiNode>,
    },
    List {
        id: String,
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        header_action: Option<UiButton>,
        selectable: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        selected: Option<String>,
        #[serde(skip_serializing_if = "String::is_empty")]
        empty_text: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        empty_detail: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        compact: bool,
        items: Vec<UiListItem>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        footer_left: Vec<UiButton>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        footer_right: Vec<UiButton>,
    },
    Checklist {
        id: String,
        title: String,
        items: Vec<UiChecklistItem>,
    },
    Progress {
        label: String,
        detail: String,
        fraction: f32,
        #[serde(skip_serializing_if = "Option::is_none")]
        cancel_action_id: Option<String>,
    },
    CopyLink {
        label: String,
        url: String,
    },
    Columns {
        left: Vec<UiNode>,
        right: Vec<UiNode>,
        split_pct: u8,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PluginTrayItem {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right_label: Option<String>,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<PluginTrayItem>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub separator: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub keep_open: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct NotifyAction {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct HaEntitySpec {
    pub id: String,
    pub kind: HaEntityKind,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginMessage {
    Ready {
        protocol: u32,
        status: String,
    },
    Status {
        badge: String,
        tone: Tone,
        detail: String,
    },
    Ui {
        doc: UiDocument,
    },
    Tray {
        #[serde(skip_serializing_if = "Option::is_none")]
        item: Option<PluginTrayItem>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        items: Vec<PluginTrayItem>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        drop_enabled: bool,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        open_menu: bool,
    },
    Notify {
        id: String,
        title: String,
        message: String,
        sound: bool,
        actions: Vec<NotifyAction>,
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
    #[allow(dead_code)]
    OpenUrl {
        url: String,
    },
    HaRegister {
        entities: Vec<HaEntitySpec>,
        plugin_switch: bool,
    },
    HaState {
        id: String,
        state: String,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostMessage {
    Init {
        data_dir: String,
        #[allow(dead_code)]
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
    Shutdown,
}
