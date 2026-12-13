//! Home Assistant resource URL scoping and private per-user temporary files.
use crate::home_assistant::Settings as HaSettings;
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(super) fn same_ha_origin(parsed: &url::Url, ha: &HaSettings) -> bool {
    ha.configured()
        && url::Url::parse(&ha.url).is_ok_and(|base| {
            base.scheme() == parsed.scheme()
                && base.host_str() == parsed.host_str()
                && base.port_or_known_default() == parsed.port_or_known_default()
        })
}

pub(super) fn resolve_ha_resource_url(
    raw: &str,
    ha: &HaSettings,
    kind: &str,
) -> Result<(url::Url, bool)> {
    let parsed = if raw.starts_with('/') {
        ensure!(
            ha.configured(),
            "Relative {kind} path requires Home Assistant connection"
        );
        let base = url::Url::parse(&ha.url).context("Invalid Home Assistant URL")?;
        base.join(raw)
            .with_context(|| format!("Invalid relative {kind} URL"))?
    } else {
        url::Url::parse(raw).with_context(|| format!("Invalid {kind} URL"))?
    };
    ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "URL for {kind} must use http or https"
    );
    ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "URL for {kind} must not embed credentials"
    );
    let attach_ha_auth = same_ha_origin(&parsed, ha);
    Ok((parsed, attach_ha_auth))
}

pub(super) fn create_private_temp_file(
    dir_name: &str,
    prefix: &str,
    ext: &str,
    stale_after: Duration,
) -> std::io::Result<(fs::File, PathBuf)> {
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let dir = private_temp_dir(dir_name)?;
    cleanup_stale_files(&dir, stale_after);

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let pid = std::process::id();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    loop {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{prefix}-{pid}-{stamp}-{seq}.{ext}"));
        match options.open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

fn private_temp_dir(dir_name: &str) -> std::io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    #[cfg(not(target_os = "linux"))]
    let base = std::env::temp_dir();

    #[cfg(target_os = "linux")]
    let scoped_name = {
        use std::os::unix::fs::MetadataExt;
        match fs::metadata("/proc/self") {
            Ok(meta) => format!("{dir_name}-{}", meta.uid()),
            Err(_) => dir_name.to_owned(),
        }
    };
    #[cfg(not(target_os = "linux"))]
    let scoped_name = dir_name.to_owned();

    let dir = base.join(scoped_name);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Refusing to use non-directory temp path",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            if let Ok(self_meta) = fs::metadata("/proc/self")
                && meta.uid() != self_meta.uid()
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Temp directory is owned by another user",
                ));
            }
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Refusing to use temp directory with group or world permissions",
            ));
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(&dir)?;
    }
    Ok(dir)
}

fn cleanup_stale_files(dir: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = SystemTime::now().checked_sub(max_age).unwrap_or(UNIX_EPOCH);
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.modified().is_ok_and(|m| m < cutoff) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_temp_file_uses_restricted_permissions_and_unique_names() -> Result<()> {
        let dir_name = format!("hexaagent-privtmp-test-{}", std::process::id());
        let (f1, p1) = create_private_temp_file(&dir_name, "item", "bin", Duration::from_secs(60))?;
        let (f2, p2) = create_private_temp_file(&dir_name, "item", "bin", Duration::from_secs(60))?;
        drop((f1, f2));
        assert_ne!(p1, p2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::symlink_metadata(&p1)?.permissions().mode() & 0o777;
            let dir_mode = fs::symlink_metadata(p1.parent().unwrap())?
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }
        if let Some(parent) = p1.parent() {
            let _ = fs::remove_dir_all(parent);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn private_temp_dir_rejects_group_or_world_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir_name = format!("hexaagent-privtmp-perm-{}", std::process::id());
        let (_, probe) = create_private_temp_file(&dir_name, "p", "bin", Duration::from_secs(60))?;
        let dir = probe.parent().unwrap().to_path_buf();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
        let err = create_private_temp_file(&dir_name, "p", "bin", Duration::from_secs(60))
            .expect_err("must refuse directory with group/world permissions");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
