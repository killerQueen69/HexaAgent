//! Pure-Rust cross-platform PDF page counter (no external binaries or OS metadata needed).
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const MAX_SCAN_BYTES: u64 = 8 * 1024 * 1024;
const EDGE_SCAN_BYTES: u64 = 256 * 1024;
const CHUNK_BYTES: usize = 64 * 1024;
const OVERLAP_BYTES: usize = 2048;

fn stream_scan_range(
    file: &mut File,
    start: u64,
    len: u64,
    buf: &mut Vec<u8>,
    saw_header: &mut bool,
    max_tree: &mut Option<u32>,
    leaf_total: &mut u32,
) -> Option<()> {
    if len == 0 {
        return Some(());
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    buf.clear();
    let mut remaining = len;
    let mut overlap = 0usize;
    while remaining > 0 {
        if overlap > 0 {
            let keep_from = buf.len().saturating_sub(overlap);
            buf.copy_within(keep_from.., 0);
            buf.truncate(overlap);
        } else {
            buf.clear();
        }
        let want = (CHUNK_BYTES.saturating_sub(buf.len())).min(remaining as usize);
        let old_len = buf.len();
        buf.resize(old_len + want, 0);
        let n = file.read(&mut buf[old_len..]).ok()?;
        buf.truncate(old_len + n);
        if n == 0 {
            break;
        }
        remaining = remaining.saturating_sub(n as u64);

        if start == 0 && overlap == 0 && !*saw_header {
            *saw_header =
                buf.starts_with(b"%PDF-") || buf.windows(5).take(1024).any(|w| w == b"%PDF-");
            if !*saw_header {
                return None;
            }
        }
        if let Some(c) = scan_pages_tree_count(buf) {
            *max_tree = Some(max_tree.map_or(c, |m| m.max(c)));
        }
        // Only count leaf objects in the newly read region (skip overlap prefix to avoid double-counting).
        let leaf_slice = if overlap > 0 {
            &buf[overlap.saturating_sub(24)..]
        } else {
            buf.as_slice()
        };
        *leaf_total = leaf_total.saturating_add(count_page_leaf_objects(leaf_slice));
        overlap = buf.len().min(OVERLAP_BYTES);
    }
    Some(())
}

pub fn count_pdf_pages(path: &Path) -> Option<u32> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }

    let mut buf = Vec::with_capacity(CHUNK_BYTES);
    let mut saw_header = false;
    let mut max_tree: Option<u32> = None;
    let mut leaf_total = 0u32;

    if len <= EDGE_SCAN_BYTES * 2 {
        stream_scan_range(
            &mut file,
            0,
            len,
            &mut buf,
            &mut saw_header,
            &mut max_tree,
            &mut leaf_total,
        )?;
        return max_tree.or_else(|| (leaf_total > 0).then_some(leaf_total));
    }

    // Fast path for larger PDFs: scan first 256 KB + last 256 KB with a single 64 KB buffer
    // where root /Pages catalogs live in the vast majority of PDFs.
    stream_scan_range(
        &mut file,
        0,
        EDGE_SCAN_BYTES,
        &mut buf,
        &mut saw_header,
        &mut max_tree,
        &mut leaf_total,
    )?;
    let tail_start = len.saturating_sub(EDGE_SCAN_BYTES);
    stream_scan_range(
        &mut file,
        tail_start,
        len - tail_start,
        &mut buf,
        &mut saw_header,
        &mut max_tree,
        &mut leaf_total,
    )?;
    if let Some(count) = max_tree {
        return Some(count);
    }

    // Fallback: stream additional bytes up to MAX_SCAN_BYTES reusing the same 64 KB buffer.
    let mid_budget = MAX_SCAN_BYTES.saturating_sub(EDGE_SCAN_BYTES * 2);
    let mid_len = tail_start.saturating_sub(EDGE_SCAN_BYTES).min(mid_budget);
    if mid_len > 0 {
        stream_scan_range(
            &mut file,
            EDGE_SCAN_BYTES.saturating_sub(OVERLAP_BYTES as u64),
            mid_len.saturating_add(OVERLAP_BYTES as u64),
            &mut buf,
            &mut saw_header,
            &mut max_tree,
            &mut leaf_total,
        )?;
    }
    max_tree.or_else(|| (leaf_total > 0).then_some(leaf_total))
}

#[cfg(test)]
pub fn count_pdf_pages_in_bytes(data: &[u8]) -> Option<u32> {
    if !data.starts_with(b"%PDF-") && !data.windows(5).take(1024).any(|w| w == b"%PDF-") {
        return None;
    }
    if let Some(count) = scan_pages_tree_count(data) {
        return Some(count);
    }
    let leaves = count_page_leaf_objects(data);
    (leaves > 0).then_some(leaves)
}

fn scan_pages_tree_count(data: &[u8]) -> Option<u32> {
    let mut max_count: Option<u32> = None;
    let mut i = 0usize;
    while i + 12 < data.len() {
        if let Some(pos) = find_subslice(&data[i..], b"/Pages") {
            let abs = i + pos;
            // Ensure `/Pages` isn't a prefix of another PDF name like `/PagesTree`.
            let after = abs + 6;
            if after < data.len() && is_pdf_name_char(data[after]) {
                i = after;
                continue;
            }
            // Look backwards up to 16 bytes for `/Type` (making sure this is a Pages dictionary,
            // not a `/Pages 2 0 R` reference in `/Catalog`).
            let back_start = abs.saturating_sub(16);
            let before = &data[back_start..abs];
            if is_type_keyword_before(before) {
                // Search within enclosing dictionary window for `/Count <digits>`.
                let dict_start = find_dict_start(data, back_start);
                let dict_end = find_dict_end(data, after);
                if let Some(c) = extract_count_in_slice(&data[dict_start..dict_end]) {
                    max_count = Some(max_count.map_or(c, |m| m.max(c)));
                }
            }
            i = after;
        } else {
            break;
        }
    }
    max_count
}

fn count_page_leaf_objects(data: &[u8]) -> u32 {
    let mut count = 0u32;
    let mut i = 0usize;
    while i + 10 < data.len() {
        if let Some(pos) = find_subslice(&data[i..], b"/Page") {
            let abs = i + pos;
            let after = abs + 5;
            if after < data.len() && is_pdf_name_char(data[after]) {
                i = after;
                continue;
            }
            let back_start = abs.saturating_sub(16);
            if is_type_keyword_before(&data[back_start..abs]) {
                count = count.saturating_add(1);
            }
            i = after;
        } else {
            break;
        }
    }
    count
}

fn is_type_keyword_before(slice: &[u8]) -> bool {
    let Some(pos) = find_subslice_rev(slice, b"/Type") else {
        return false;
    };
    slice[pos + 5..]
        .iter()
        .all(|b| b.is_ascii_whitespace() || *b == 0)
}

fn find_dict_start(data: &[u8], from: usize) -> usize {
    let limit = from.saturating_sub(512);
    let mut i = from;
    while i >= limit + 2 {
        if data[i - 2] == b'<' && data[i - 1] == b'<' {
            return i - 2;
        }
        i -= 1;
    }
    limit
}

fn find_dict_end(data: &[u8], from: usize) -> usize {
    let limit = (from + 1024).min(data.len());
    let mut depth = 1i32;
    let mut i = from;
    while i + 1 < limit {
        if data[i] == b'<' && data[i + 1] == b'<' {
            depth += 1;
            i += 2;
        } else if data[i] == b'>' && data[i + 1] == b'>' {
            depth -= 1;
            i += 2;
            if depth <= 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    limit
}

fn extract_count_in_slice(slice: &[u8]) -> Option<u32> {
    let mut i = 0usize;
    while i + 6 < slice.len() {
        if let Some(pos) = find_subslice(&slice[i..], b"/Count") {
            let mut cursor = i + pos + 6;
            if cursor < slice.len() && is_pdf_name_char(slice[cursor]) {
                i = cursor;
                continue;
            }
            while cursor < slice.len() && slice[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            let start = cursor;
            while cursor < slice.len() && slice[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if cursor > start
                && let Ok(text) = std::str::from_utf8(&slice[start..cursor])
                && let Ok(n) = text.parse::<u32>()
                && n > 0
            {
                return Some(n);
            }
            i = cursor;
        } else {
            break;
        }
    }
    None
}

fn is_pdf_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_subslice_rev(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_root_pages_tree_max() {
        let pdf = b"%PDF-1.7\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 124 >> endobj\n\
3 0 obj << /Type /Pages /Count 60 /Kids [] >> endobj\n\
4 0 obj << /Type /Pages /Count 64 /Kids [] >> endobj\n";
        assert_eq!(count_pdf_pages_in_bytes(pdf), Some(124));
    }

    #[test]
    fn counts_when_count_precedes_type_pages() {
        let pdf = b"%PDF-1.5\n2 0 obj << /Count 88 /Type /Pages /Kids [] >> endobj\n";
        assert_eq!(count_pdf_pages_in_bytes(pdf), Some(88));
    }

    #[test]
    fn falls_back_to_leaf_page_objects() {
        let pdf = b"%PDF-1.4\n\
1 0 obj << /Type /Page >> endobj\n\
2 0 obj << /Type /Page >> endobj\n\
3 0 obj << /Type /Page >> endobj\n";
        assert_eq!(count_pdf_pages_in_bytes(pdf), Some(3));
    }

    #[test]
    fn ignores_non_pdf_files() {
        assert_eq!(count_pdf_pages_in_bytes(b"hello world"), None);
    }

    #[test]
    fn streams_large_pdf_and_cross_chunk_pages_dict() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boundary.pdf");
        // Place /Type /Pages /Count across the 64 KB chunk boundary inside a >600 KB file.
        let mut data = Vec::with_capacity(700 * 1024);
        data.extend_from_slice(b"%PDF-1.7\n");
        data.resize(CHUNK_BYTES - 12, b' ');
        data.extend_from_slice(b"1 0 obj << /Type /Pages /Count 342 /Kids [] >> endobj\n");
        data.resize(700 * 1024, b' ');
        data.extend_from_slice(b"\n%%EOF\n");
        std::fs::write(&path, &data).unwrap();
        assert_eq!(count_pdf_pages(&path), Some(342));
    }
}
