//! Settings, favorites persistence, strict filename sanitization, and duplicate numbering.
use crate::protocol::DEFAULT_PORT;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

const SETTINGS_FILE: &str = "settings.toml";
const FAVORITES_FILE: &str = "favorites.toml";
const MAX_FILENAME_BYTES: usize = 240;
const MAX_PATH_DEPTH: usize = 32;

const RESERVED_WINDOWS_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub receive_enabled: bool,
    pub alias: String,
    pub port: u16,
    pub save_dir: String,
    pub quick_save: bool,
    pub pin: String,
    pub web_share: bool,
    pub verify_checksums: bool,
    pub clear_queue_after_send: bool,
    pub tray_enabled: bool,
    pub ha_expose_plugin_switch: bool,
    pub ha_expose_receive: bool,
    pub ha_expose_quick_save: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let alias = gethostname::gethostname()
            .to_string_lossy()
            .trim()
            .trim_end_matches(".local")
            .to_owned();
        let alias = if alias.is_empty() {
            "HexaAgent".into()
        } else {
            alias
        };
        Self {
            receive_enabled: true,
            alias,
            port: DEFAULT_PORT,
            save_dir: default_downloads_dir().to_string_lossy().into_owned(),
            quick_save: false,
            pin: String::new(),
            web_share: false,
            verify_checksums: true,
            clear_queue_after_send: true,
            tray_enabled: true,
            ha_expose_plugin_switch: true,
            ha_expose_receive: true,
            ha_expose_quick_save: true,
        }
    }
}

impl Settings {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(SETTINGS_FILE);
        match fs::read_to_string(&path) {
            Ok(raw) => toml::from_str(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        fs::create_dir_all(data_dir)?;
        let raw = toml::to_string_pretty(self)?;
        atomic_write(&data_dir.join(SETTINGS_FILE), raw.as_bytes())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoritePeer {
    pub fingerprint: String,
    pub alias: String,
    pub ip: String,
    pub port: u16,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct FavoritesFile {
    peers: Vec<FavoritePeer>,
}

pub fn load_favorites(data_dir: &Path) -> Vec<FavoritePeer> {
    let path = data_dir.join(FAVORITES_FILE);
    match fs::read_to_string(&path) {
        Ok(raw) => toml::from_str::<FavoritesFile>(&raw)
            .map(|f| f.peers)
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

pub fn save_favorites(data_dir: &Path, peers: &[FavoritePeer]) -> Result<()> {
    fs::create_dir_all(data_dir)?;
    let raw = toml::to_string_pretty(&FavoritesFile {
        peers: peers.to_vec(),
    })?;
    atomic_write(&data_dir.join(FAVORITES_FILE), raw.as_bytes())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn default_downloads_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let dl = home.join("Downloads");
    if dl.is_dir() { dl } else { home }
}

/// Sanitize a single untrusted path segment (no separators, no `..`, no control chars,
/// no Windows illegal chars or reserved device names).
fn sanitize_segment(raw: &str) -> String {
    let mut clean: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .collect();

    // Prevent leading/trailing dots/spaces and `..` segments.
    clean = clean.trim_matches([' ', '.']).to_owned();
    while clean.contains("..") {
        clean = clean.replace("..", "_");
    }
    clean = clean.trim_matches([' ', '.']).to_owned();
    if clean.is_empty() {
        clean = "untitled".into();
    }

    // Guard Windows reserved device names (e.g. CON, NUL.txt).
    let stem_lower = clean.split('.').next().unwrap_or("").to_ascii_lowercase();
    if RESERVED_WINDOWS_NAMES.contains(&stem_lower.as_str()) {
        clean.insert(0, '_');
    }

    // Enforce byte cap while preserving valid UTF-8 boundaries.
    if clean.len() > MAX_FILENAME_BYTES {
        let mut out = String::new();
        for ch in clean.chars() {
            if out.len() + ch.len_utf8() > MAX_FILENAME_BYTES {
                break;
            }
            out.push(ch);
        }
        clean = out.trim_end_matches([' ', '.']).to_owned();
        if clean.is_empty() {
            clean = "untitled".into();
        }
    }
    clean
}

/// Strictly sanitize an untrusted peer filename (strips separators, `..`, controls,
/// Windows illegal chars & reserved device names) into a safe single path segment.
pub fn sanitize_filename(raw: &str) -> String {
    // Take only the last segment if peer sent a folder-prefixed name.
    let base = raw
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
        .unwrap_or("untitled");
    sanitize_segment(base)
}

fn has_drive_prefix(seg: &str) -> bool {
    let b = seg.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Sanitize a peer-supplied relative path (e.g. `MyFolder/sub/file.txt` from a LocalSend v2
/// folder transfer) into safe path segments that stay strictly inside the save directory.
/// Any traversal (`..`), absolute prefix (`/`, `\`, `C:`), or excessive depth collapses
/// safely to the sanitized basename only.
pub fn sanitize_relative_path(raw: &str) -> Vec<String> {
    if raw.starts_with(['/', '\\']) || has_drive_prefix(raw) {
        return vec![sanitize_filename(raw)];
    }
    let mut parts = Vec::new();
    for seg in raw.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return vec![sanitize_filename(raw)];
        }
        parts.push(sanitize_segment(seg));
        if parts.len() > MAX_PATH_DEPTH {
            return vec![sanitize_filename(raw)];
        }
    }
    if parts.is_empty() {
        parts.push("untitled".into());
    }
    parts
}

/// Sanitize a single-line display string from a remote peer.
pub fn sanitize_display(raw: &str) -> String {
    raw.chars()
        .filter_map(|c| match c {
            '\t' | '\n' | '\r' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

/// Resolve a non-colliding file path inside `dir`, auto-renaming duplicates (`name (1).ext`).
pub fn unique_path(dir: &Path, filename: &str) -> PathBuf {
    let safe = sanitize_filename(filename);
    let candidate = dir.join(&safe);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = match safe.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
        _ => (safe.as_str(), None),
    };
    for n in 1u32..10_000 {
        let next = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let p = dir.join(next);
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{stem}-{}", uuid::Uuid::new_v4()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn sanitize_blocks_traversal_and_reserved_names() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("..\\..\\evil.exe"), "evil.exe");
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("nul"), "_nul");
        assert_eq!(sanitize_filename("a:b*c?d.png"), "a_b_c_d.png");
        assert_eq!(sanitize_filename("..."), "untitled");
        assert_eq!(sanitize_filename("hello\x00world.txt"), "helloworld.txt");
    }

    #[test]
    fn sanitize_relative_preserves_folders_and_blocks_traversal() {
        assert_eq!(
            sanitize_relative_path("MyFolder/sub/photo.jpg"),
            vec!["MyFolder", "sub", "photo.jpg"]
        );
        assert_eq!(
            sanitize_relative_path("MyFolder\\sub\\photo.jpg"),
            vec!["MyFolder", "sub", "photo.jpg"]
        );
        assert_eq!(
            sanitize_relative_path("MyFolder/CON/a:b.txt"),
            vec!["MyFolder", "_CON", "a_b.txt"]
        );
        assert_eq!(sanitize_relative_path("../../etc/passwd"), vec!["passwd"]);
        assert_eq!(sanitize_relative_path("/etc/passwd"), vec!["passwd"]);
        assert_eq!(
            sanitize_relative_path("C:\\Windows\\evil.exe"),
            vec!["evil.exe"]
        );
    }

    #[test]
    fn unique_path_numbers_duplicates() {
        let dir = std::env::temp_dir().join(format!(
            "hexa-ls-uniq-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let p0 = unique_path(&dir, "report.pdf");
        assert_eq!(p0.file_name().unwrap(), "report.pdf");
        fs::write(&p0, b"a").unwrap();
        let p1 = unique_path(&dir, "report.pdf");
        assert_eq!(p1.file_name().unwrap(), "report (1).pdf");
        fs::write(&p1, b"b").unwrap();
        let p2 = unique_path(&dir, "report.pdf");
        assert_eq!(p2.file_name().unwrap(), "report (2).pdf");
        let _ = fs::remove_dir_all(dir);
    }
}
