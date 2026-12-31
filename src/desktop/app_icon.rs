use super::notifications::LocalIcon;
use crate::plugins::protocol::TrayIconState;
use anyhow::Result;
use std::io::Write;
#[cfg(any(windows, target_os = "linux"))]
use std::{
    fs,
    path::{Path, PathBuf},
};

pub const SIZE: u32 = 32;
#[cfg(target_os = "macos")]
const TRAY_ICON_SIZE: u32 = 36;
#[cfg(not(target_os = "macos"))]
const TRAY_ICON_SIZE: u32 = SIZE;
const ICON_PNG: &[u8] = include_bytes!("../../assets/hexa-icon.png");

fn downscale_rgba(src: &[u8], src_w: u32, src_h: u32, dst_size: u32) -> (Vec<u8>, u32, u32) {
    if src_w <= dst_size && src_h <= dst_size {
        return (src.to_vec(), src_w, src_h);
    }
    let dst_w = dst_size;
    let dst_h = dst_size;
    let mut out = Vec::with_capacity((dst_w * dst_h * 4) as usize);
    for dy in 0..dst_h {
        let y0 = (dy * src_h) / dst_h;
        let y1 = (((dy + 1) * src_h) / dst_h).max(y0 + 1).min(src_h);
        for dx in 0..dst_w {
            let x0 = (dx * src_w) / dst_w;
            let x1 = (((dx + 1) * src_w) / dst_w).max(x0 + 1).min(src_w);
            let mut sum = [0u32; 4];
            let mut count = 0u32;
            for sy in y0..y1 {
                let row = (sy * src_w) as usize;
                for sx in x0..x1 {
                    let i = (row + sx as usize) * 4;
                    sum[0] += u32::from(src[i]);
                    sum[1] += u32::from(src[i + 1]);
                    sum[2] += u32::from(src[i + 2]);
                    sum[3] += u32::from(src[i + 3]);
                    count += 1;
                }
            }
            let half = count / 2;
            out.extend_from_slice(&[
                ((sum[0] + half) / count) as u8,
                ((sum[1] + half) / count) as u8,
                ((sum[2] + half) / count) as u8,
                ((sum[3] + half) / count) as u8,
            ]);
        }
    }
    (out, dst_w, dst_h)
}

fn app_icon_rgba() -> Result<(Vec<u8>, u32, u32)> {
    let decoder = png::Decoder::new(std::io::Cursor::new(ICON_PNG));
    let mut reader = decoder.read_info()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf)?;
    let bytes = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => bytes
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|c| [c[0], c[1], c[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|c| [c[0], c[0], c[0], c[1]])
            .collect(),
        png::ColorType::Grayscale => bytes.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        _ => anyhow::bail!("Unsupported tray icon color type"),
    };
    Ok(downscale_rgba(
        &rgba,
        info.width,
        info.height,
        TRAY_ICON_SIZE,
    ))
}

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

fn mic_rgba(state: TrayIconState, mic_active: bool) -> Vec<u8> {
    let color = match state {
        TrayIconState::Normal | TrayIconState::Mixed if mic_active => [249, 115, 22],
        TrayIconState::Muted => [239, 68, 68],
        TrayIconState::Mixed | TrayIconState::Error => [234, 170, 20],
        TrayIconState::Normal => [140, 145, 153],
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
            TrayIconState::Muted => slash || (mic && !slash_gap),
            TrayIconState::Mixed | TrayIconState::Error => mic || mark,
            TrayIconState::Normal => mic,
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

pub fn tray_rgba(
    state: TrayIconState,
    mic_active: bool,
    camera_active: bool,
) -> Result<(Vec<u8>, u32, u32)> {
    if camera_active {
        Ok((dot_rgba([239, 68, 68]), SIZE, SIZE))
    } else if mic_active && matches!(state, TrayIconState::Normal | TrayIconState::Mixed) {
        Ok((dot_rgba([249, 115, 22]), SIZE, SIZE))
    } else if state == TrayIconState::Normal {
        app_icon_rgba()
    } else {
        Ok((mic_rgba(state, false), SIZE, SIZE))
    }
}

pub fn icon_rgba(icon: LocalIcon) -> Vec<u8> {
    match icon {
        LocalIcon::MicUse => mic_rgba(TrayIconState::Normal, true),
        LocalIcon::Camera => rasterize([249, 115, 22], |a, b| {
            let body = (2.5..=15.5).contains(&a) && (6.5..=17.5).contains(&b);
            let lens_dist = ((a - 9.0).powi(2) + (b - 12.0).powi(2)).sqrt();
            let lens_ring = (2.2..=3.2).contains(&lens_dist);
            let cone = (15.5..=21.5).contains(&a) && (b - 12.0).abs() <= 1.8 + (a - 15.5) * 0.65;
            (body && !lens_ring) || cone
        }),
        LocalIcon::Warning => rasterize([234, 170, 20], |a, b| {
            let dx = (a - 12.0).abs();
            let tri = (3.5..=20.0).contains(&b) && dx <= (b - 3.0) * 0.56;
            let excl = (11.0..=13.0).contains(&a)
                && ((8.5..=14.2).contains(&b) || (15.7..=17.6).contains(&b));
            tri && !excl
        }),
        LocalIcon::Remote => rasterize([59, 130, 246], |a, b| {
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

pub fn write_notification_thumbnail<W: Write>(writer: W, icon: LocalIcon) -> Result<()> {
    let mut encoder = png::Encoder::new(writer, SIZE, SIZE);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut png_writer = encoder.write_header()?;
    png_writer.write_image_data(&icon_rgba(icon))?;
    Ok(())
}

#[cfg(any(windows, target_os = "linux"))]
pub fn notification_png(config_path: &Path, icon: LocalIcon) -> Option<PathBuf> {
    let name = match icon {
        LocalIcon::MicUse => "notif-mic-use.png",
        LocalIcon::Camera => "notif-camera.png",
        LocalIcon::Warning => "notif-warning.png",
        LocalIcon::Remote => "notif-remote.png",
    };
    let dir = config_path.with_file_name("icons");
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join(name);
    if !path.is_file() {
        let mut buf = Vec::new();
        write_notification_thumbnail(&mut buf, icon).ok()?;
        crate::atomic_file::replace(&path, &buf).ok()?;
    }
    Some(path)
}
