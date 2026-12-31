//! Outbound LocalSend v2.1 client: walks files/folders, computes streaming SHA-256,
//! negotiates `prepare-upload`, streams `upload`, supports mid-transfer `cancel`, and sends text.
use crate::{
    discovery::{LocalInfo, Peer, build_http_client, build_upload_client},
    identity::Identity,
    protocol::{FileDto, PrepareUploadRequest, PrepareUploadResponse},
};
use anyhow::{Context, Result, bail};
use futures_util::{StreamExt, TryStreamExt};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{fs::File, sync::mpsc};
use tokio_util::{io::ReaderStream, sync::CancellationToken};
use uuid::Uuid;
use walkdir::WalkDir;

const READ_BUFFER_BYTES: u64 = 256 * 1024;
const MAX_CONCURRENT_UPLOADS: usize = 3;

#[derive(Clone, Debug)]
pub struct QueuedFile {
    pub id: String,
    pub path: PathBuf,
    pub display_name: String,
    pub size: u64,
}

#[derive(Debug)]
pub enum SendProgress {
    Started {
        peer_ip: std::net::IpAddr,
        session_id: String,
    },
    Transferring {
        file_name: String,
        sent_bytes: u64,
        total_bytes: u64,
    },
    Finished {
        count: usize,
        peer_alias: String,
        is_clipboard: bool,
    },
    Failed(String),
}

/// Expand dropped/picked files & folders into a flat list of `QueuedFile`s.
pub fn collect_paths(paths: &[PathBuf]) -> Vec<QueuedFile> {
    let mut out = Vec::new();
    for raw in paths {
        if raw.is_file() {
            if let Ok(meta) = std::fs::metadata(raw) {
                let name = raw
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file".into());
                out.push(QueuedFile {
                    id: Uuid::new_v4().to_string(),
                    path: raw.clone(),
                    display_name: name,
                    size: meta.len(),
                });
            }
        } else if raw.is_dir() {
            let root_name = raw
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty());
            for entry in WalkDir::new(raw).into_iter().flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                if let Ok(meta) = entry.metadata() {
                    let inner = entry
                        .path()
                        .strip_prefix(raw)
                        .unwrap_or(entry.path())
                        .to_string_lossy()
                        .replace('\\', "/");
                    let rel = match &root_name {
                        Some(root) => format!("{root}/{inner}"),
                        None => inner,
                    };
                    out.push(QueuedFile {
                        id: Uuid::new_v4().to_string(),
                        path: entry.path().to_path_buf(),
                        display_name: rel,
                        size: meta.len(),
                    });
                }
            }
        }
    }
    out
}

fn peer_base_url(peer: &Peer) -> String {
    let host = match peer.ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
    };
    format!("{}://{host}:{}", peer.protocol.as_str(), peer.port)
}

pub async fn send_files(
    identity: Identity,
    local_info: LocalInfo,
    peer: Peer,
    files: Vec<QueuedFile>,
    pin: Option<String>,
    cancel: CancellationToken,
    progress_tx: mpsc::UnboundedSender<SendProgress>,
) {
    let res = send_files_inner(
        &identity,
        &local_info,
        &peer,
        &files,
        pin.as_deref(),
        &cancel,
        &progress_tx,
    )
    .await;
    match res {
        Ok(count) => {
            let _ = progress_tx.send(SendProgress::Finished {
                count,
                peer_alias: peer.alias,
                is_clipboard: false,
            });
        }
        Err(err) => {
            eprintln!(
                "localsend send_files to {} ({}:{}) failed: {err:#}",
                peer.alias, peer.ip, peer.port
            );
            let _ = progress_tx.send(SendProgress::Failed(format!("{err:#}")));
        }
    }
}

async fn send_files_inner(
    identity: &Identity,
    local_info: &LocalInfo,
    peer: &Peer,
    files: &[QueuedFile],
    pin: Option<&str>,
    cancel: &CancellationToken,
    progress_tx: &mpsc::UnboundedSender<SendProgress>,
) -> Result<usize> {
    let expected_fp = (peer.fingerprint.len() == 64).then(|| peer.fingerprint.clone());
    let client = build_upload_client(identity, expected_fp)?;
    let base = peer_base_url(peer);

    let mut dto_map = HashMap::new();
    let mut by_id = HashMap::new();
    for q in files {
        let mime = mime_guess::from_path(&q.path)
            .first_or_octet_stream()
            .to_string();
        dto_map.insert(
            q.id.clone(),
            FileDto {
                id: q.id.clone(),
                file_name: q.display_name.clone(),
                size: q.size,
                file_type: mime,
                // Omit upfront SHA-256 (matching official LocalSend) so large files/folders
                // deliver the prepare-upload accept prompt immediately over TLS.
                sha256: None,
                preview: None,
                metadata: None,
            },
        );
        by_id.insert(q.id.clone(), q);
    }

    let mut prep_url = format!("{base}/api/localsend/v2/prepare-upload");
    if let Some(p) = pin.filter(|s| !s.is_empty()) {
        let encoded: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("pin", p)
            .finish();
        prep_url.push('?');
        prep_url.push_str(&encoded);
    }

    let req_body = PrepareUploadRequest {
        info: local_info.register_dto(),
        files: dto_map,
    };

    let prep_fut = async {
        let resp = client
            .post(&prep_url)
            .json(&req_body)
            .send()
            .await
            .context("prepare-upload failed")?;

        match resp.status().as_u16() {
            204 => bail!("No files accepted by {}", peer.alias),
            401 => bail!("PIN required or incorrect"),
            403 => bail!("Transfer declined by {}", peer.alias),
            409 => bail!("{} is busy with another transfer", peer.alias),
            429 => bail!("Too many PIN attempts — wait before retrying"),
            s if !(200..300).contains(&s) => bail!("Peer returned HTTP {s}"),
            _ => {}
        }

        resp.json::<PrepareUploadResponse>()
            .await
            .context("Invalid prepare-upload response")
    };

    let prep = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            let _ = fire_cancel(&client, &base, None).await;
            bail!("Cancelled");
        }
        r = prep_fut => r?,
    };
    if prep.files.is_empty() {
        bail!("No files accepted by {}", peer.alias);
    }
    let _ = progress_tx.send(SendProgress::Started {
        peer_ip: peer.ip,
        session_id: prep.session_id.clone(),
    });
    let total_bytes: u64 = prep
        .files
        .keys()
        .filter_map(|id| by_id.get(id).map(|q| q.size))
        .sum();
    let sent_so_far = Arc::new(AtomicU64::new(0));
    let last_emit = Arc::new(std::sync::Mutex::new(Instant::now()));
    let tasks: Vec<(String, String, QueuedFile)> = prep
        .files
        .iter()
        .filter_map(|(id, token)| {
            by_id
                .get(id)
                .map(|q| (id.clone(), token.clone(), (*q).clone()))
        })
        .collect();
    let total_files = tasks.len();
    let session_id = prep.session_id.clone();
    let client_ref = client.clone();
    let base_ref = base.clone();

    let upload_res: Result<()> = futures_util::stream::iter(tasks)
        .map(move |(file_id, token, q)| {
            let counter = Arc::clone(&sent_so_far);
            let last_emit = Arc::clone(&last_emit);
            let ptx = progress_tx.clone();
            let cancel = cancel.clone();
            let session_id = session_id.clone();
            let client = client_ref.clone();
            let base = base_ref.clone();
            async move {
                if cancel.is_cancelled() {
                    bail!("Cancelled");
                }
                let file = File::open(&q.path)
                    .await
                    .with_context(|| format!("Cannot open {}", q.display_name))?;
                let file_size = file
                    .metadata()
                    .await
                    .with_context(|| format!("Cannot stat {}", q.display_name))?
                    .len();
                let file_sent = Arc::new(AtomicU64::new(0));
                let file_sent_ref = Arc::clone(&file_sent);
                let name = q.display_name.clone();

                let buf_cap = file_size.clamp(4 * 1024, READ_BUFFER_BYTES) as usize;
                let stream_counter = Arc::clone(&counter);
                let stream_ptx = ptx.clone();
                let stream = ReaderStream::with_capacity(file, buf_cap).map_ok(move |chunk| {
                    let n = chunk.len() as u64;
                    file_sent_ref.fetch_add(n, Ordering::Relaxed);
                    let done = stream_counter.fetch_add(n, Ordering::Relaxed) + n;
                    if let Ok(mut ts) = last_emit.lock()
                        && ts.elapsed() >= Duration::from_millis(150)
                    {
                        *ts = Instant::now();
                        let _ = stream_ptx.send(SendProgress::Transferring {
                            file_name: name.clone(),
                            sent_bytes: done,
                            total_bytes,
                        });
                    }
                    chunk
                });

                let query: String = url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("sessionId", &session_id)
                    .append_pair("fileId", &file_id)
                    .append_pair("token", &token)
                    .finish();
                let upload_url = format!("{base}/api/localsend/v2/upload?{query}");
                let up_fut = async {
                    let up_resp = client
                        .post(&upload_url)
                        .header("Content-Type", "application/octet-stream")
                        .header("Content-Length", file_size.to_string())
                        .body(reqwest::Body::wrap_stream(stream))
                        .send()
                        .await
                        .with_context(|| {
                            format!(
                                "upload request failed for {} ({}/{} bytes)",
                                q.display_name,
                                file_sent.load(Ordering::Relaxed),
                                file_size
                            )
                        })?;
                    if !up_resp.status().is_success() {
                        let status = up_resp.status().as_u16();
                        let detail = up_resp.text().await.unwrap_or_default();
                        let detail = detail.trim();
                        if detail.is_empty() {
                            bail!("Upload failed for {} with HTTP {status}", q.display_name);
                        }
                        bail!(
                            "Upload failed for {} with HTTP {status}: {detail}",
                            q.display_name
                        );
                    }
                    Ok(())
                };

                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => bail!("Cancelled"),
                    r = up_fut => r?,
                }
                let done = counter.load(Ordering::Relaxed);
                let _ = ptx.send(SendProgress::Transferring {
                    file_name: q.display_name,
                    sent_bytes: done,
                    total_bytes,
                });
                Ok(())
            }
        })
        .buffer_unordered(MAX_CONCURRENT_UPLOADS)
        .try_collect::<Vec<()>>()
        .await
        .map(|_| ());

    if let Err(err) = upload_res {
        let _ = fire_cancel(&client, &base, Some(&prep.session_id)).await;
        return Err(err);
    }
    if cancel.is_cancelled() {
        let _ = fire_cancel(&client, &base, Some(&prep.session_id)).await;
        bail!("Cancelled");
    }
    Ok(total_files)
}

async fn fire_cancel(client: &reqwest::Client, base: &str, session_id: Option<&str>) -> Result<()> {
    let url = match session_id {
        Some(sid) => {
            let query: String = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("sessionId", sid)
                .finish();
            format!("{base}/api/localsend/v2/cancel?{query}")
        }
        None => format!("{base}/api/localsend/v2/cancel"),
    };
    let _ = client
        .post(url)
        .timeout(Duration::from_secs(2))
        .send()
        .await;
    Ok(())
}

/// Send plain clipboard text to peer using LocalSend's `text/plain` preview transfer.
pub async fn send_text(
    identity: Identity,
    local_info: LocalInfo,
    peer: Peer,
    text: String,
    pin: Option<String>,
) -> Result<()> {
    let expected_fp = (peer.fingerprint.len() == 64).then(|| peer.fingerprint.clone());
    let client = build_http_client(&identity, expected_fp)?;
    let base = peer_base_url(&peer);

    let file_id = Uuid::new_v4().to_string();
    let sha: String = Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut files = HashMap::new();
    files.insert(
        file_id.clone(),
        FileDto {
            id: file_id.clone(),
            file_name: format!("{file_id}.txt"),
            size: text.len() as u64,
            file_type: "text/plain".into(),
            sha256: Some(sha),
            preview: Some(text.clone()),
            metadata: None,
        },
    );

    let mut prep_url = format!("{base}/api/localsend/v2/prepare-upload");
    if let Some(p) = pin.as_deref().filter(|s| !s.is_empty()) {
        let encoded: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("pin", p)
            .finish();
        prep_url.push('?');
        prep_url.push_str(&encoded);
    }

    let resp = client
        .post(&prep_url)
        .json(&PrepareUploadRequest {
            info: local_info.register_dto(),
            files,
        })
        .send()
        .await?;

    match resp.status().as_u16() {
        204 => return Ok(()),
        401 => bail!("PIN required or incorrect"),
        403 => bail!("Transfer declined by {}", peer.alias),
        409 => bail!("{} is busy with another transfer", peer.alias),
        429 => bail!("Too many PIN attempts — wait before retrying"),
        s if !(200..300).contains(&s) => bail!("Peer returned HTTP {s}"),
        _ => {}
    }
    // If peer returned 200 with a token, upload the UTF-8 text body too.
    if let Ok(prep) = resp.json::<PrepareUploadResponse>().await
        && let Some(token) = prep.files.get(&file_id)
    {
        let query: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("sessionId", &prep.session_id)
            .append_pair("fileId", &file_id)
            .append_pair("token", token)
            .finish();
        client
            .post(format!("{base}/api/localsend/v2/upload?{query}"))
            .body(text)
            .send()
            .await?
            .error_for_status()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_paths_keeps_root_folder_and_subdirs() {
        let base = std::env::temp_dir().join(format!(
            "hexa-ls-collect-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let folder = base.join("Vacation");
        let sub = folder.join("Day1");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(folder.join("notes.txt"), b"hi").unwrap();
        std::fs::write(sub.join("pic.jpg"), b"img").unwrap();

        let mut names: Vec<String> = collect_paths(&[folder])
            .into_iter()
            .map(|q| q.display_name)
            .collect();
        names.sort();
        assert_eq!(names, vec!["Vacation/Day1/pic.jpg", "Vacation/notes.txt"]);

        let _ = std::fs::remove_dir_all(&base);
    }
}
