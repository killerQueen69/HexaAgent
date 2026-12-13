use super::notifications::LocalIcon;
use crate::privacy::MicState;

pub const SIZE: u32 = 32;

fn rasterize(color: [u8; 3], mut inside: impl FnMut(f32, f32) -> bool) -> Vec<u8> {
    let size = SIZE;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let mut hits = 0;
            for sy in 0..4 {
                for sx in 0..4 {
                    let a = (x as f32 + (sx as f32 + 0.5) / 4.0) * 24.0 / size as f32;
                    let b = (y as f32 + (sy as f32 + 0.5) / 4.0) * 24.0 / size as f32;
                    if inside(a, b) {
                        hits += 1;
                    }
                }
            }
            rgba.extend_from_slice(&[color[0], color[1], color[2], (hits * 255 / 16) as u8]);
        }
    }
    rgba
}

// Small transparent icons are rasterized once per state change, with a slash
// for muted and a separate warning mark for mixed/error (not color alone).
pub fn rgba(state: MicState, capture_active: bool) -> Vec<u8> {
    let color = match state {
        MicState::Enabled | MicState::Mixed if capture_active => [249, 115, 22],
        MicState::Muted => [239, 68, 68],
        MicState::Mixed | MicState::Error => [234, 170, 20],
        MicState::Enabled | MicState::Unknown => [140, 145, 153],
    };
    rasterize(color, |a, b| {
        let dx = a - 12.0;
        let cap = dx * dx + (b - b.clamp(6.0, 11.5)).powi(2) <= 3.0f32.powi(2);
        let arc = b >= 11.0 && ((dx * dx + (b - 11.0).powi(2)).sqrt() - 6.0).abs() <= 0.95;
        let arms = dx.abs() >= 5.05 && dx.abs() <= 6.95 && (9.5..=11.0).contains(&b);
        let stand = dx.abs() <= 0.95 && (17.0..=20.5).contains(&b)
            || (8.0..=16.0).contains(&a) && (20.0..=21.8).contains(&b);
        let slash = (a - b).abs() < 1.2 && (2.5..=21.5).contains(&a) && (2.5..=21.5).contains(&b);
        let slash_gap = (a - b).abs() < 2.7;
        let mark =
            (19.3..=21.2).contains(&a) && ((3.0..=9.0).contains(&b) || (10.5..=12.4).contains(&b));
        let mic = cap || arc || arms || stand;
        match state {
            MicState::Muted => slash || (mic && !slash_gap),
            MicState::Mixed | MicState::Error => mic || mark,
            _ => mic,
        }
    })
}

fn dot_rgba(fill: [u8; 3]) -> Vec<u8> {
    const INNER_R2: f32 = 6.0 * 6.0;
    const OUTER_R2: f32 = 7.5 * 7.5;
    let size = SIZE;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let mut fill_hits = 0u32;
            let mut outline_hits = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let dx = (x as f32 + (sx as f32 + 0.5) / 4.0) * 24.0 / size as f32 - 12.0;
                    let dy = (y as f32 + (sy as f32 + 0.5) / 4.0) * 24.0 / size as f32 - 12.0;
                    let r2 = dx * dx + dy * dy;
                    if r2 <= INNER_R2 {
                        fill_hits += 1;
                    } else if r2 <= OUTER_R2 {
                        outline_hits += 1;
                    }
                }
            }
            let hits = fill_hits + outline_hits;
            let pixel = match (
                (fill[0] as u32 * fill_hits).checked_div(hits),
                (fill[1] as u32 * fill_hits).checked_div(hits),
                (fill[2] as u32 * fill_hits).checked_div(hits),
            ) {
                (Some(r), Some(g), Some(b)) => [r as u8, g as u8, b as u8, (hits * 255 / 16) as u8],
                _ => [0, 0, 0, 0],
            };
            rgba.extend_from_slice(&pixel);
        }
    }
    rgba
}

pub fn tray_rgba(state: MicState, capture_active: bool, camera_active: bool) -> Vec<u8> {
    if camera_active {
        dot_rgba([239, 68, 68])
    } else if capture_active && matches!(state, MicState::Enabled | MicState::Mixed) {
        dot_rgba([249, 115, 22])
    } else {
        rgba(state, false)
    }
}

pub fn local_icon_rgba(icon: LocalIcon) -> Vec<u8> {
    match icon {
        LocalIcon::Mic(state, capture_active) => rgba(state, capture_active),
        LocalIcon::Camera => rasterize([249, 115, 22], |a, b| {
            // Rounded camera body with lens cutout + right-side viewfinder cone.
            let body = (2.5..=15.5).contains(&a) && (6.5..=17.5).contains(&b);
            let lens_dist = ((a - 9.0).powi(2) + (b - 12.0).powi(2)).sqrt();
            let lens_ring = (2.2..=3.2).contains(&lens_dist);
            let cone = (15.5..=21.5).contains(&a) && (b - 12.0).abs() <= 1.8 + (a - 15.5) * 0.65;
            (body && !lens_ring) || cone
        }),
        LocalIcon::DoorPrivacy { locked } => {
            let color = if locked { [239, 68, 68] } else { [34, 197, 94] };
            rasterize(color, |a, b| {
                // Shield silhouette with center keyhole/check cutout.
                let dx = (a - 12.0).abs();
                let top = (3.0..=12.5).contains(&b) && dx <= 7.5;
                let bottom =
                    (12.5..=21.0).contains(&b) && dx <= 7.5 * (1.0 - (b - 12.5) / 9.0).max(0.0);
                let shield = top || bottom;
                let cutout = if locked {
                    // Padlock bar / keyhole in center
                    ((a - 12.0).powi(2) + (b - 10.5).powi(2)) <= 1.8f32.powi(2)
                        || (11.1..=12.9).contains(&a) && (11.5..=15.5).contains(&b)
                } else {
                    // Open / checkmark cutout
                    let leg1 = (a - 9.5) >= 0.0
                        && (a - 11.4) <= 0.0
                        && ((b - 12.0) - (a - 9.5)).abs() <= 1.0;
                    let leg2 = (a - 11.0) >= 0.0
                        && (a - 15.5) <= 0.0
                        && ((b - 13.8) + (a - 11.0) * 0.95).abs() <= 1.0;
                    leg1 || leg2
                };
                shield && !cutout
            })
        }
        LocalIcon::Warning => rasterize([234, 170, 20], |a, b| {
            let dx = (a - 12.0).abs();
            let tri = (3.5..=20.0).contains(&b) && dx <= (b - 3.0) * 0.56;
            let excl = (11.0..=13.0).contains(&a)
                && ((8.5..=14.2).contains(&b) || (15.7..=17.6).contains(&b));
            tri && !excl
        }),
        LocalIcon::Remote => rasterize([59, 130, 246], |a, b| {
            // Crisp lightning / action bolt inside a clean ring.
            let dist = ((a - 12.0).powi(2) + (b - 12.0).powi(2)).sqrt();
            let ring = (8.0..=9.6).contains(&dist);
            let upper_bolt = (6.0..=12.2).contains(&b)
                && a >= 12.2 - (b - 6.0) * 0.65
                && a <= 13.6 - (b - 6.0) * 0.25;
            let lower_bolt = (11.5..=18.0).contains(&b)
                && a >= 10.6 + (18.0 - b) * 0.25
                && a <= 12.2 + (18.0 - b) * 0.65;
            ring || upper_bolt || lower_bolt
        }),
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn local_icon_slug(icon: LocalIcon) -> String {
    match icon {
        LocalIcon::Mic(state, capture_active) => format!("{state:?}-{capture_active}"),
        LocalIcon::Camera => "camera".into(),
        LocalIcon::DoorPrivacy { locked: true } => "door-locked".into(),
        LocalIcon::DoorPrivacy { locked: false } => "door-open".into(),
        LocalIcon::Warning => "warning".into(),
        LocalIcon::Remote => "remote".into(),
    }
}

fn write_png(output: impl std::io::Write, size: u32, pixels: &[u8]) -> anyhow::Result<()> {
    let mut encoder = png::Encoder::new(output, size, size);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(pixels)?;
    writer.finish()?;
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn write_notification_thumbnail(
    output: impl std::io::Write,
    icon: LocalIcon,
) -> anyhow::Result<()> {
    // macOS controls the attachment slot. Transparent padding centers the smaller glyph.
    const PADDING: usize = 16;
    const THUMBNAIL_SIZE: usize = SIZE as usize + PADDING * 2;
    const ROW_BYTES: usize = THUMBNAIL_SIZE * 4;
    let mut pixels = vec![0; THUMBNAIL_SIZE * ROW_BYTES];
    let artwork = local_icon_rgba(icon);
    let (rows, _) = artwork.as_chunks::<{ SIZE as usize * 4 }>();
    for (index, row) in rows.iter().enumerate() {
        let start = (index + PADDING) * ROW_BYTES + PADDING * 4;
        pixels[start..start + row.len()].copy_from_slice(row);
    }
    write_png(output, THUMBNAIL_SIZE as u32, &pixels)
}

#[cfg(any(windows, target_os = "linux"))]
pub fn notification_png(
    config: &std::path::Path,
    icon: LocalIcon,
) -> anyhow::Result<std::path::PathBuf> {
    use std::fs;

    // Keep one file per appearance so a notification can load its own icon later.
    let path = std::path::absolute(config)?
        .with_file_name(format!(".hexa-agent-{}.png", local_icon_slug(icon)));
    let mut bytes = Vec::new();
    write_png(&mut bytes, SIZE, &local_icon_rgba(icon))?;
    if fs::read(&path)
        .as_deref()
        .is_ok_and(|current| current == bytes)
    {
        return Ok(path);
    }
    crate::atomic_file::replace(&path, &bytes)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmuted_input_only_gets_a_capture_color_while_in_use() {
        let idle = rgba(MicState::Enabled, false);
        assert_eq!(idle, rgba(MicState::Unknown, false));
        assert!(
            rgba(MicState::Enabled, true)
                .as_chunks::<4>()
                .0
                .contains(&[249, 115, 22, 255])
        );
    }

    #[test]
    fn notification_png_preserves_indicator_pixels() -> anyhow::Result<()> {
        for (state, capture_active) in [
            (MicState::Muted, false),
            (MicState::Enabled, false),
            (MicState::Enabled, true),
        ] {
            let mut encoded = Vec::new();
            write_png(&mut encoded, SIZE, &rgba(state, capture_active))?;
            let mut reader = png::Decoder::new(encoded.as_slice()).read_info()?;
            let mut decoded = vec![0; reader.output_buffer_size()];
            let frame = reader.next_frame(&mut decoded)?;
            assert_eq!((frame.width, frame.height), (SIZE, SIZE));
            assert_eq!(decoded, rgba(state, capture_active));
        }
        Ok(())
    }

    #[test]
    fn tray_icon_uses_outlined_dots_for_active_mic_and_camera() {
        let mic = tray_rgba(MicState::Enabled, true, false);
        let mic_px = mic.as_chunks::<4>().0;
        assert!(mic_px.contains(&[249, 115, 22, 255]));
        assert!(mic_px.contains(&[0, 0, 0, 255]));

        let cam = tray_rgba(MicState::Enabled, true, true);
        let cam_px = cam.as_chunks::<4>().0;
        assert!(cam_px.contains(&[239, 68, 68, 255]));
        assert!(cam_px.contains(&[0, 0, 0, 255]));

        assert_eq!(
            tray_rgba(MicState::Enabled, false, false),
            rgba(MicState::Enabled, false)
        );
        assert_eq!(
            tray_rgba(MicState::Muted, false, false),
            rgba(MicState::Muted, false)
        );
    }

    #[test]
    fn all_local_icons_render_visible_pixels() -> anyhow::Result<()> {
        let icons = [
            ("icon_camera", LocalIcon::Camera),
            ("icon_door_locked", LocalIcon::DoorPrivacy { locked: true }),
            ("icon_door_open", LocalIcon::DoorPrivacy { locked: false }),
            ("icon_warning", LocalIcon::Warning),
            ("icon_remote", LocalIcon::Remote),
        ];
        let snap_dir = std::env::var_os("HEXA_SNAPSHOT_DIR").map(std::path::PathBuf::from);
        for (name, icon) in icons {
            let pixels = local_icon_rgba(icon);
            assert_eq!(pixels.len(), (SIZE * SIZE * 4) as usize);
            let opaque = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] > 128)
                .count();
            assert!(opaque > 40, "{name} should have visible artwork");
            if let Some(dir) = &snap_dir {
                let mut png_bytes = Vec::new();
                write_png(&mut png_bytes, SIZE, &pixels)?;
                std::fs::write(dir.join(format!("{name}.png")), png_bytes)?;
            }
        }
        Ok(())
    }
}
