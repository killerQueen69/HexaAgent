//! Persistent TOML configuration for Hexa-KVM.
use anyhow::{Context, Result};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub const DEFAULT_PORT: u16 = 4242;
pub const DEFAULT_RELEASE_HOTKEY: &str = "Ctrl+Alt+Escape";
const CONFIG_FILE: &str = "config.toml";
const MAX_PEERS: usize = 8;

/// Whether this computer owns the physical mouse/keyboard or receives input from a Host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceRole {
    /// Physical mouse & keyboard are plugged into this computer.
    #[default]
    Host,
    /// Controlled remotely by a Host computer on the LAN.
    Client,
}

impl DeviceRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Client => "client",
        }
    }

    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "host" => Some(Self::Host),
            "client" => Some(Self::Client),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Host => "Host (Physical Mouse & Keyboard)",
            Self::Client => "Client (Receive Remote Input)",
        }
    }
}

/// Screen edge used to cross to a remote computer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenEdge {
    Left,
    #[default]
    Right,
    Top,
    Bottom,
}

impl ScreenEdge {
    pub const ALL: [Self; 4] = [Self::Left, Self::Right, Self::Top, Self::Bottom];

    pub fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }

    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "top" => Some(Self::Top),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Top => "Top",
            Self::Bottom => "Bottom",
        }
    }

    pub fn edge_label(self) -> &'static str {
        match self {
            Self::Left => "Left Edge",
            Self::Right => "Right Edge",
            Self::Top => "Top Edge",
            Self::Bottom => "Bottom Edge",
        }
    }

    pub fn to_wire(self) -> u8 {
        match self {
            Self::Left => 0,
            Self::Right => 1,
            Self::Top => 2,
            Self::Bottom => 3,
        }
    }

    pub fn from_wire(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Top),
            3 => Some(Self::Bottom),
            _ => None,
        }
    }
}

/// Client-side edge that returns cursor control back to the Host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReturnEdge {
    /// Automatically opposite of the edge the Host crossed from.
    #[default]
    Auto,
    Left,
    Right,
    Top,
    Bottom,
}

impl ReturnEdge {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }

    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "auto" => Some(Self::Auto),
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "top" => Some(Self::Top),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
    }

    pub fn resolve(self, entered_edge: ScreenEdge) -> ScreenEdge {
        match self {
            Self::Auto => entered_edge,
            Self::Left => ScreenEdge::Left,
            Self::Right => ScreenEdge::Right,
            Self::Top => ScreenEdge::Top,
            Self::Bottom => ScreenEdge::Bottom,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardMode {
    /// Sync clipboard automatically whenever cursor crosses between computers.
    #[default]
    OnSwitch,
    /// Also poll local clipboard every ~1.5s while connected.
    Continuous,
    /// Disable clipboard sharing.
    Off,
}

impl ClipboardMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OnSwitch => "on_switch",
            Self::Continuous => "continuous",
            Self::Off => "off",
        }
    }

    pub fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "on_switch" => Some(Self::OnSwitch),
            "continuous" => Some(Self::Continuous),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerConfig {
    pub id: String,
    pub name: String,
    /// `host:port` or bare IP/hostname (defaults to `DEFAULT_PORT`).
    pub address: String,
    pub edge: ScreenEdge,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Stable device fingerprint learned via discovery or TLS handshake; allows automatic
    /// IP updates if the peer gets a new DHCP lease after reboot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

impl PeerConfig {
    pub fn normalized_socket_addr(&self) -> String {
        let trimmed = self.address.trim();
        if trimmed.contains(':') {
            trimmed.to_owned()
        } else {
            format!("{trimmed}:{DEFAULT_PORT}")
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_release_hotkey() -> String {
    DEFAULT_RELEASE_HOTKEY.to_owned()
}

pub fn default_device_name() -> String {
    let raw = gethostname::gethostname().to_string_lossy().into_owned();
    let clean = raw
        .trim()
        .trim_end_matches(".local")
        .trim_end_matches(".lan");
    if clean.is_empty() {
        "Desktop".into()
    } else {
        clean.chars().take(48).collect()
    }
}

pub fn generate_pairing_secret() -> String {
    let mut bytes = [0u8; 4];
    let rng = SystemRandom::new();
    let _ = rng.fill(&mut bytes);
    let num = u32::from_be_bytes(bytes) % 1_000_000;
    format!("{num:06}")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KvmConfig {
    pub role: DeviceRole,
    pub enabled: bool,
    pub device_name: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub pairing_secret: String,
    pub peers: Vec<PeerConfig>,
    pub client_return_edge: ReturnEdge,
    pub clipboard_mode: ClipboardMode,
    pub swap_cmd_ctrl: bool,
    #[serde(default = "default_release_hotkey")]
    pub release_hotkey: String,
    #[serde(default = "default_true")]
    pub show_tray: bool,
}

impl Default for KvmConfig {
    fn default() -> Self {
        Self {
            role: DeviceRole::Host,
            enabled: false,
            device_name: default_device_name(),
            port: DEFAULT_PORT,
            pairing_secret: generate_pairing_secret(),
            peers: Vec::new(),
            client_return_edge: ReturnEdge::Auto,
            clipboard_mode: ClipboardMode::OnSwitch,
            swap_cmd_ctrl: false,
            release_hotkey: DEFAULT_RELEASE_HOTKEY.into(),
            show_tray: true,
        }
    }
}

impl KvmConfig {
    pub fn load(data_dir: &Path) -> Self {
        let path = config_path(data_dir);
        let Ok(raw) = fs::read_to_string(&path) else {
            let cfg = Self::default();
            let _ = cfg.save(data_dir);
            return cfg;
        };
        let mut cfg: Self = toml::from_str(&raw).unwrap_or_default();
        if cfg.device_name.trim().is_empty() {
            cfg.device_name = default_device_name();
        }
        if cfg.port == 0 {
            cfg.port = DEFAULT_PORT;
        }
        if cfg.pairing_secret.trim().is_empty() {
            cfg.pairing_secret = generate_pairing_secret();
        }
        cfg.peers.truncate(MAX_PEERS);
        cfg
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        fs::create_dir_all(data_dir)
            .with_context(|| format!("Could not create {}", data_dir.display()))?;
        let raw = toml::to_string_pretty(self)?;
        atomic_write(&config_path(data_dir), raw.as_bytes())
    }

    /// Assign or add a peer on an edge. Only one enabled peer may occupy a given edge.
    pub fn upsert_peer(&mut self, peer: PeerConfig) -> Result<()> {
        if peer.enabled {
            for existing in &mut self.peers {
                if existing.id != peer.id && existing.edge == peer.edge {
                    existing.enabled = false;
                }
            }
        }
        if let Some(slot) = self.peers.iter_mut().find(|p| p.id == peer.id) {
            *slot = peer;
            return Ok(());
        }
        anyhow::ensure!(
            self.peers.len() < MAX_PEERS,
            "At most {MAX_PEERS} peers are supported"
        );
        self.peers.push(peer);
        Ok(())
    }

    pub fn peer_on_edge(&self, edge: ScreenEdge) -> Option<&PeerConfig> {
        self.peers.iter().find(|p| p.enabled && p.edge == edge)
    }

    pub fn first_free_edge(&self) -> ScreenEdge {
        ScreenEdge::ALL
            .into_iter()
            .find(|&edge| self.peer_on_edge(edge).is_none())
            .unwrap_or(ScreenEdge::Right)
    }
}

fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CONFIG_FILE)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn config_roundtrip_and_single_peer_per_edge() {
        let dir = std::env::temp_dir().join(format!(
            "hexa-kvm-cfg-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut cfg = KvmConfig {
            role: DeviceRole::Host,
            enabled: true,
            ..Default::default()
        };
        cfg.upsert_peer(PeerConfig {
            id: "p1".into(),
            name: "Mac".into(),
            address: "192.168.1.20".into(),
            edge: ScreenEdge::Right,
            enabled: true,
            fingerprint: Some("AABBCCDD".into()),
        })
        .unwrap();
        cfg.upsert_peer(PeerConfig {
            id: "p2".into(),
            name: "Linux".into(),
            address: "192.168.1.30:4242".into(),
            edge: ScreenEdge::Right,
            enabled: true,
            fingerprint: None,
        })
        .unwrap();
        // Second enabled peer on Right disables first peer on Right.
        assert!(!cfg.peers[0].enabled);
        assert!(cfg.peers[1].enabled);
        assert_eq!(cfg.peers[0].normalized_socket_addr(), "192.168.1.20:4242");

        cfg.save(&dir).unwrap();
        let loaded = KvmConfig::load(&dir);
        assert_eq!(loaded, cfg);
        let _ = fs::remove_dir_all(dir);
    }
}
