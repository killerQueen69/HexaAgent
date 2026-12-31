//! Remote plugin catalog fetch + 1-click SHA-256 verified install & uninstall.
use super::protocol::{PROTOCOL_VERSION, PluginId};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::Path,
};

pub const DEFAULT_CATALOG_URL: &str =
    "https://github.com/killerQueen69/HexaAgent/releases/latest/download/plugins-catalog.json";
const MAX_CATALOG_BYTES: usize = 256 * 1024;
const MAX_PLUGIN_BINARY_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogAsset {
    pub url: String,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogPlugin {
    pub id: PluginId,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub bin: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub targets: BTreeMap<String, CatalogAsset>,
}

impl CatalogPlugin {
    pub fn current_asset(&self) -> Option<&CatalogAsset> {
        self.targets.get(current_platform_key()?)
    }
}

#[derive(Debug, Deserialize)]
struct CatalogFile {
    protocol: u32,
    #[serde(default)]
    plugins: Vec<CatalogPlugin>,
}

/// Platform key matching `.github/workflows/package.yml` `matrix.platform`.
pub const fn current_platform_key() -> Option<&'static str> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("windows-x64")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("macos-apple-silicon")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("macos-intel")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("linux-x64")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("linux-arm64")
    } else {
        None
    }
}

fn validate_https_url(raw: &str) -> Result<url::Url> {
    let parsed = url::Url::parse(raw).context("Invalid URL")?;
    ensure!(
        parsed.scheme() == "https",
        "Plugin download URL must use https"
    );
    Ok(parsed)
}

fn validate_sha256_hex(raw: &str) -> Result<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    ensure!(
        trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid SHA-256 digest in catalog"
    );
    Ok(trimmed)
}

fn validate_bin_name(bin: &str) -> Result<&str> {
    let trimmed = bin.trim();
    ensure!(!trimmed.is_empty(), "Plugin binary name is empty");
    let path = Path::new(trimmed);
    let mut comps = path.components();
    ensure!(
        matches!(comps.next(), Some(std::path::Component::Normal(_))) && comps.next().is_none(),
        "Plugin binary name must be a single filename"
    );
    Ok(trimmed)
}

pub fn fetch_catalog() -> Result<Vec<CatalogPlugin>> {
    let raw_url = std::env::var("HEXA_PLUGINS_CATALOG_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_CATALOG_URL.into());
    validate_https_url(&raw_url)?;

    let client = crate::home_assistant::download_http_client()?;
    let resp = client
        .get(&raw_url)
        .call()
        .map_err(|e| anyhow::anyhow!("Could not fetch plugin catalog: {e}"))?;
    let mut buf = Vec::new();
    resp.into_reader()
        .take((MAX_CATALOG_BYTES + 1) as u64)
        .read_to_end(&mut buf)?;
    ensure!(buf.len() <= MAX_CATALOG_BYTES, "Plugin catalog too large");
    parse_catalog(&buf)
}

fn parse_catalog(bytes: &[u8]) -> Result<Vec<CatalogPlugin>> {
    let parsed: CatalogFile = serde_json::from_slice(bytes).context("Invalid plugin catalog")?;
    ensure!(
        parsed.protocol == PROTOCOL_VERSION,
        "Unsupported plugin catalog protocol {}",
        parsed.protocol
    );
    Ok(parsed
        .plugins
        .into_iter()
        .filter(|p| p.current_asset().is_some())
        .collect())
}

pub fn install_plugin(plugins_dir: &Path, entry: &CatalogPlugin) -> Result<()> {
    let asset = entry
        .current_asset()
        .context("Plugin has no binary for this platform")?;
    validate_https_url(&asset.url)?;
    let expected_sha = validate_sha256_hex(&asset.sha256)?;
    let bin_name = validate_bin_name(&entry.bin)?;

    let client = crate::home_assistant::download_http_client()?;
    let resp = client
        .get(&asset.url)
        .call()
        .map_err(|e| anyhow::anyhow!("Download failed: {e}"))?;
    let mut reader = resp.into_reader();
    install_from_reader(plugins_dir, entry, bin_name, &expected_sha, &mut reader)
}

fn install_from_reader<R: Read>(
    plugins_dir: &Path,
    entry: &CatalogPlugin,
    bin_name: &str,
    expected_sha: &str,
    reader: &mut R,
) -> Result<()> {
    let plugin_dir = plugins_dir.join(entry.id.as_str());
    fs::create_dir_all(&plugin_dir)
        .with_context(|| format!("Could not create {}", plugin_dir.display()))?;

    let final_bin_name = if cfg!(windows) && !bin_name.to_ascii_lowercase().ends_with(".exe") {
        format!("{bin_name}.exe")
    } else {
        bin_name.to_owned()
    };
    let final_bin = plugin_dir.join(&final_bin_name);
    let tmp_bin = plugin_dir.join(format!(".{final_bin_name}.{}.part", std::process::id()));

    let write_res = (|| -> Result<String> {
        let mut out = fs::File::create(&tmp_bin)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > MAX_PLUGIN_BINARY_BYTES {
                bail!("Plugin binary exceeds {MAX_PLUGIN_BINARY_BYTES} byte limit");
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        out.sync_all()?;
        Ok(hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect())
    })();

    let actual_sha = match write_res {
        Ok(sha) => sha,
        Err(err) => {
            let _ = fs::remove_file(&tmp_bin);
            return Err(err);
        }
    };

    if actual_sha != expected_sha {
        let _ = fs::remove_file(&tmp_bin);
        bail!("SHA-256 mismatch (expected {expected_sha}, got {actual_sha})");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_bin, fs::Permissions::from_mode(0o755))?;
    }

    if let Err(err) = fs::rename(&tmp_bin, &final_bin) {
        let _ = fs::remove_file(&tmp_bin);
        return Err(err.into());
    }

    let manifest_toml = render_manifest(entry, bin_name)?;
    crate::atomic_file::replace(&plugin_dir.join("plugin.toml"), manifest_toml.as_bytes())?;
    Ok(())
}

#[derive(Serialize)]
struct WrittenManifest<'a> {
    protocol: u32,
    id: &'a str,
    name: &'a str,
    version: &'a str,
    description: &'a str,
    bin: &'a str,
    autostart: bool,
    capabilities: &'a [String],
}

fn render_manifest(entry: &CatalogPlugin, bin_name: &str) -> Result<String> {
    let manifest = WrittenManifest {
        protocol: PROTOCOL_VERSION,
        id: entry.id.as_str(),
        name: &entry.name,
        version: &entry.version,
        description: &entry.description,
        bin: bin_name,
        autostart: true,
        capabilities: &entry.capabilities,
    };
    Ok(toml::to_string_pretty(&manifest)?)
}

/// Remove an installed plugin directory strictly confined under `plugins_dir`.
pub fn uninstall_plugin(plugins_dir: &Path, id: &PluginId) -> Result<()> {
    let target = plugins_dir.join(id.as_str());
    if !target.exists() {
        return Ok(());
    }
    let canon_root = fs::canonicalize(plugins_dir)?;
    let canon_target = fs::canonicalize(&target)?;
    ensure!(
        canon_target.starts_with(&canon_root) && canon_target != canon_root,
        "Refusing to delete path outside plugins directory"
    );
    fs::remove_dir_all(&canon_target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hexa-cat-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn install_verifies_sha256_writes_valid_manifest_and_uninstalls() {
        let root = temp_dir("install");
        let payload = b"#!/bin/sh\necho ok\n";
        let sha: String = Sha256::digest(payload)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let entry = CatalogPlugin {
            id: PluginId::parse("localsend").unwrap(),
            name: "LocalSend".into(),
            version: "0.1.0".into(),
            description: "LAN transfer".into(),
            bin: "hexa-localsend".into(),
            capabilities: vec!["ui".into(), "ha".into()],
            targets: BTreeMap::new(),
        };

        // Bad SHA-256 must fail and leave no binary behind.
        let bad = "0".repeat(64);
        assert!(
            install_from_reader(
                &root,
                &entry,
                "hexa-localsend",
                &bad,
                &mut Cursor::new(payload),
            )
            .is_err()
        );
        assert!(!root.join("localsend").join("plugin.toml").exists());

        // Good SHA-256 installs binary + valid manifest loadable by `load_manifest_in_dir`.
        install_from_reader(
            &root,
            &entry,
            "hexa-localsend",
            &sha,
            &mut Cursor::new(payload),
        )
        .unwrap();
        let (manifest, _bin) =
            crate::plugins::load_manifest_in_dir(&root.join("localsend")).unwrap();
        assert_eq!(manifest.id.as_str(), "localsend");
        assert_eq!(manifest.version, "0.1.0");

        // Uninstall removes the directory cleanly.
        uninstall_plugin(&root, &entry.id).unwrap();
        assert!(!root.join("localsend").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn parses_catalog_for_current_platform() {
        let Some(key) = current_platform_key() else {
            return;
        };
        let raw = format!(
            r#"{{
              "protocol": 1,
              "plugins": [{{
                "id": "localsend",
                "name": "LocalSend",
                "version": "0.1.0",
                "description": "LAN file transfer",
                "bin": "hexa-localsend",
                "capabilities": ["ui", "ha"],
                "targets": {{
                  "{key}": {{
                    "url": "https://github.com/killerQueen69/HexaAgent/releases/download/v0.1.0/hexa-localsend",
                    "sha256": "{}"
                  }}
                }}
              }}]
            }}"#,
            "a".repeat(64)
        );
        let plugins = parse_catalog(raw.as_bytes()).unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].id.as_str(), "localsend");
    }
}
