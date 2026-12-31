//! Path and string template expansion with path-traversal sanitization.
use crate::media::MediaInfo;
use chrono::{DateTime, Local};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct DirRoots {
    pub home: PathBuf,
    pub downloads: PathBuf,
    pub desktop: PathBuf,
    pub documents: PathBuf,
    pub pictures: PathBuf,
    pub videos: PathBuf,
    pub music: PathBuf,
}

impl DirRoots {
    pub fn system() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        Self {
            downloads: dirs::download_dir().unwrap_or_else(|| home.join("Downloads")),
            desktop: dirs::desktop_dir().unwrap_or_else(|| home.join("Desktop")),
            documents: dirs::document_dir().unwrap_or_else(|| home.join("Documents")),
            pictures: dirs::picture_dir().unwrap_or_else(|| home.join("Pictures")),
            videos: dirs::video_dir().unwrap_or_else(|| home.join("Videos")),
            music: dirs::audio_dir().unwrap_or_else(|| home.join("Music")),
            home,
        }
    }

    #[cfg(test)]
    pub fn under(root: &Path) -> Self {
        Self {
            home: root.to_path_buf(),
            downloads: root.join("Downloads"),
            desktop: root.join("Desktop"),
            documents: root.join("Documents"),
            pictures: root.join("Pictures"),
            videos: root.join("Videos"),
            music: root.join("Music"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TemplateContext {
    pub path: PathBuf,
    pub captures: Vec<String>,
    pub media: Option<MediaInfo>,
    pub dest: Option<PathBuf>,
    pub now: DateTime<Local>,
    pub roots: DirRoots,
}

/// Sanitize a single interpolated value so untrusted filenames/captures cannot inject
/// path separators or traversal segments (`..`, `/`, `\`, NUL, reserved chars).
pub fn sanitize_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '/'
            || ch == '\\'
            || ch == '\0'
            || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*')
            || ch.is_control()
        {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim().trim_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "unnamed".into()
    } else {
        trimmed.replace("..", "_")
    }
}

pub fn expand_dir_template(template: &str, roots: &DirRoots) -> PathBuf {
    let mut out = template.to_owned();
    for (token, path) in [
        ("{home}", &roots.home),
        ("{downloads}", &roots.downloads),
        ("{desktop}", &roots.desktop),
        ("{documents}", &roots.documents),
        ("{pictures}", &roots.pictures),
        ("{videos}", &roots.videos),
        ("{music}", &roots.music),
    ] {
        if out.contains(token) {
            out = out.replace(token, &path.to_string_lossy());
        }
    }
    if let Some(rest) = out.strip_prefix("~/") {
        return roots.home.join(rest);
    }
    if out == "~" {
        return roots.home.clone();
    }
    PathBuf::from(out)
}

pub fn expand_path(template: &str, ctx: &TemplateContext) -> PathBuf {
    let expanded = expand_with_mode(template, ctx, true);
    if let Some(rest) = expanded.strip_prefix("~/") {
        return ctx.roots.home.join(rest);
    }
    if expanded == "~" {
        return ctx.roots.home.clone();
    }
    PathBuf::from(expanded)
}

pub fn expand_text(template: &str, ctx: &TemplateContext) -> String {
    expand_with_mode(template, ctx, false)
}

fn expand_with_mode(template: &str, ctx: &TemplateContext, sanitize_values: bool) -> String {
    let name = ctx
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let stem = ctx
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let ext = ctx
        .path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let ext_dot = if ext.is_empty() {
        String::new()
    } else {
        format!(".{ext}")
    };
    let dir = ctx
        .path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let full_path = ctx.path.to_string_lossy().into_owned();
    let dest_str = ctx
        .dest
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let clean_val = |v: &str| -> String {
        if sanitize_values {
            sanitize_component(v)
        } else {
            v.to_owned()
        }
    };

    let mut out = String::with_capacity(template.len() + 32);
    let bytes = template.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{'
            && let Some(rel_end) = template[i + 1..].find('}')
        {
            let key = &template[i + 1..i + 1 + rel_end];
            if let Some(val) = resolve_token(
                key, ctx, &full_path, &dir, name, stem, ext, &ext_dot, &dest_str, &clean_val,
            ) {
                out.push_str(&val);
                i += rel_end + 2;
                continue;
            }
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn resolve_token(
    key: &str,
    ctx: &TemplateContext,
    full_path: &str,
    dir: &str,
    name: &str,
    stem: &str,
    ext: &str,
    ext_dot: &str,
    dest_str: &str,
    clean_val: &impl Fn(&str) -> String,
) -> Option<String> {
    let val = match key {
        "home" => ctx.roots.home.to_string_lossy().into_owned(),
        "downloads" => ctx.roots.downloads.to_string_lossy().into_owned(),
        "desktop" => ctx.roots.desktop.to_string_lossy().into_owned(),
        "documents" => ctx.roots.documents.to_string_lossy().into_owned(),
        "pictures" => ctx.roots.pictures.to_string_lossy().into_owned(),
        "videos" => ctx.roots.videos.to_string_lossy().into_owned(),
        "music" => ctx.roots.music.to_string_lossy().into_owned(),
        "path" => full_path.to_owned(),
        "dir" => dir.to_owned(),
        "dest" => dest_str.to_owned(),
        "name" => clean_val(name),
        "stem" => clean_val(stem),
        "ext" => clean_val(ext),
        "ext_dot" => {
            if ext.is_empty() {
                String::new()
            } else {
                format!(".{}", clean_val(ext))
            }
        }
        "yyyy" => ctx.now.format("%Y").to_string(),
        "mm" => ctx.now.format("%m").to_string(),
        "dd" => ctx.now.format("%d").to_string(),
        "ym" => ctx.now.format("%Y-%m").to_string(),
        "date" => ctx.now.format("%Y-%m-%d").to_string(),
        "media_title" => ctx
            .media
            .as_ref()
            .map(|m| clean_val(&m.title))
            .unwrap_or_else(|| clean_val(stem)),
        "season" => ctx
            .media
            .as_ref()
            .and_then(|m| m.season)
            .map(|s| s.to_string())
            .unwrap_or_else(|| "1".into()),
        "season:02" => ctx
            .media
            .as_ref()
            .and_then(|m| m.season)
            .map(|s| format!("{s:02}"))
            .unwrap_or_else(|| "01".into()),
        "episode" => ctx
            .media
            .as_ref()
            .and_then(|m| m.episode)
            .map(|e| e.to_string())
            .unwrap_or_else(|| "1".into()),
        "episode:02" => ctx
            .media
            .as_ref()
            .and_then(|m| m.episode)
            .map(|e| format!("{e:02}"))
            .unwrap_or_else(|| "01".into()),
        "year" => ctx
            .media
            .as_ref()
            .and_then(|m| m.year.as_deref())
            .map(clean_val)
            .unwrap_or_default(),
        "clean_stem" => ctx
            .media
            .as_ref()
            .map(|m| clean_val(&m.clean_stem))
            .unwrap_or_else(|| clean_val(stem)),
        "media_path" => build_media_path(ctx.media.as_ref(), stem, ext_dot, clean_val),
        "kind_folder" => kind_folder_for_ext(ext).to_owned(),
        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => {
            let idx = key.parse::<usize>().ok()?;
            ctx.captures
                .get(idx)
                .map(|s| clean_val(s))
                .unwrap_or_default()
        }
        _ => return None,
    };
    let _ = ext_dot;
    Some(val)
}

/// Replace `..` traversal components if any slipped into a relative rename target.
pub fn safe_filename_only(expanded: &str) -> String {
    sanitize_component(expanded)
}

fn build_media_path(
    media: Option<&MediaInfo>,
    stem: &str,
    ext_dot: &str,
    clean_val: &impl Fn(&str) -> String,
) -> String {
    use crate::rules::MediaKind;
    let Some(m) = media else {
        return format!("Unsorted Videos/{}{ext_dot}", clean_val(stem));
    };
    let title = clean_val(&m.title);
    match m.kind {
        MediaKind::TvShow => {
            let s = m.season.unwrap_or(1);
            let e = m.episode.unwrap_or(1);
            format!("TV Shows/{title} - Season {s}/{title} - S{s:02}E{e:02}{ext_dot}")
        }
        MediaKind::Anime => {
            let s = m.season.unwrap_or(1);
            let e = m.episode.unwrap_or(1);
            format!("Anime/{title} - Season {s}/{title} - S{s:02}E{e:02}{ext_dot}")
        }
        MediaKind::Movie => {
            let year = m.year.as_deref().map(clean_val).unwrap_or_default();
            if year.is_empty() {
                format!("Movie/{title}/{title}{ext_dot}")
            } else {
                format!("Movie/{title} ({year})/{title} ({year}){ext_dot}")
            }
        }
        MediaKind::AnyVideo => {
            format!("Unsorted Videos/{}{ext_dot}", clean_val(&m.clean_stem))
        }
    }
}

pub fn kind_folder_for_ext(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "pdf" => "PDF",
        "epub" | "mobi" | "azw3" | "djvu" => "Books",
        "doc" | "docx" | "pages" | "rtf" | "odt" => "Word",
        "xls" | "xlsx" | "numbers" | "csv" | "tsv" | "ods" => "Spreadsheets",
        "ppt" | "pptx" | "key" | "odp" => "Presentations",
        "txt" | "md" => "Notes",
        "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "html" | "css" | "scss" | "json" | "yaml"
        | "yml" | "toml" | "xml" | "sql" | "sh" | "zsh" | "bash" | "c" | "cpp" | "h" | "hpp"
        | "java" | "go" | "swift" | "kt" | "rb" | "php" => "Code",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "svg" | "bmp" | "tiff" => "Image",
        "mp3" | "wav" | "flac" | "aac" | "m4a" | "ogg" => "Audio",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" => "Archives",
        "pkg" | "iso" | "exe" | "msi" | "deb" | "rpm" => "Installers",
        _ => "Other",
    }
}

pub fn normalize_separators(path: &Path) -> PathBuf {
    path.components().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::MediaKind;

    #[test]
    fn expands_media_and_sanitizes_traversal() {
        let roots = DirRoots::under(Path::new("/tmp/test-home"));
        let ctx = TemplateContext {
            path: PathBuf::from("/tmp/test-home/Downloads/video.mkv"),
            captures: vec![
                "full".into(),
                "../../etc/passwd".into(),
                "clean_group".into(),
            ],
            media: Some(MediaInfo {
                kind: MediaKind::TvShow,
                title: "Bad/../Show:Name".into(),
                season: Some(3),
                episode: Some(7),
                year: None,
                clean_stem: "Bad Show".into(),
            }),
            dest: None,
            now: Local::now(),
            roots,
        };

        let media_dest = expand_path(
            "{downloads}/TV Shows/{media_title} - Season {season}/{media_title} - S{season:02}E{episode:02}{ext_dot}",
            &ctx,
        );
        let s = media_dest.to_string_lossy();
        assert!(media_dest.starts_with(Path::new("/tmp/test-home/Downloads/TV Shows")));
        assert!(!s.contains(".."));
        assert!(s.ends_with("S03E07.mkv"));

        let cap_dest = expand_path("{downloads}/{1}/{2}{ext_dot}", &ctx);
        let cs = cap_dest.to_string_lossy();
        assert!(!cs.contains(".."));
        assert_eq!(
            cap_dest.file_name().and_then(|n| n.to_str()),
            Some("clean_group.mkv")
        );
    }
}
