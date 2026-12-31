#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[allow(dead_code)]
#[path = "../../src/desktop/dialog_canvas.rs"]
mod dialog_canvas;

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    use anyhow::Context;
    use dialog_canvas::{Canvas, palette};
    use serde_json::json;
    use std::path::PathBuf;

    const WIDTH: u32 = 560;
    const WINDOW_HEIGHT: u32 = 336;
    const BACKGROUND_HEIGHT: u32 = 344;
    const APP_X: u32 = 142;
    const APPLICATIONS_X: u32 = 418;
    const ICON_Y: u32 = 112;
    const FIELD_WIDTH: u32 = 204;

    let app = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .context("Missing app bundle path")?,
    );
    let output = app.parent().context("Missing output folder")?;
    let app_name = app
        .file_name()
        .and_then(|name| name.to_str())
        .context("Invalid app bundle filename")?;
    let mut canvas = Canvas::new(WIDTH, BACKGROUND_HEIGHT, palette::BACKGROUND);
    canvas.rect(0, 0, WIDTH, 48, palette::FIELD);
    canvas.text(20, 16, "Drag to Applications", 2, palette::INK);
    canvas.rect(0, 48, WIDTH, 1, palette::BORDER);

    for (center, border) in [(APP_X, palette::BORDER), (APPLICATIONS_X, palette::FOCUS)] {
        let left = center - FIELD_WIDTH / 2;
        canvas.rect(left, 64, FIELD_WIDTH, 126, border);
        canvas.rect(left + 1, 65, FIELD_WIDTH - 2, 124, palette::FIELD);
    }

    canvas.rect(260, 114, 38, 6, palette::FOCUS);
    canvas.rect(286, 102, 8, 6, palette::FOCUS);
    canvas.rect(292, 108, 8, 6, palette::FOCUS);
    canvas.rect(298, 114, 6, 6, palette::FOCUS);
    canvas.rect(292, 120, 8, 6, palette::FOCUS);
    canvas.rect(286, 126, 8, 6, palette::FOCUS);

    canvas.rect(0, 206, WIDTH, BACKGROUND_HEIGHT - 206, palette::FIELD);
    canvas.rect(0, 206, WIDTH, 1, palette::BORDER);
    canvas.text(20, 221, "Open the app from Applications.", 1, palette::INK);

    for (scale, name) in [(1, "background.bmp"), (2, "background@2x.bmp")] {
        let (width, height) = (WIDTH * scale, BACKGROUND_HEIGHT * scale);
        let mut pixels = vec![0; (width * height) as usize];
        canvas.copy_scaled_to(&mut pixels, width, height);
        write_bitmap(output.join(name), width, height, &pixels)?;
    }

    let settings = json!({
        "format": "UDZO",
        "filesystem": "HFS+",
        "files": [app],
        "symlinks": {"Applications": "/Applications"},
        "default_view": "icon-view",
        "window_rect": [[180, 180], [WIDTH, WINDOW_HEIGHT]],
        "show_toolbar": false,
        "show_sidebar": false,
        "show_status_bar": false,
        "show_pathbar": false,
        "background": output.join("background.png"),
        "icon_size": 88,
        "text_size": 13,
        "icon_locations": {
            (app_name): [APP_X, ICON_Y],
            "Applications": [APPLICATIONS_X, ICON_Y],
        },
    });
    serde_json::to_writer(
        std::fs::File::create(output.join("layout.json"))?,
        &settings,
    )?;
    Ok(())
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn write_bitmap(
    path: std::path::PathBuf,
    width: u32,
    height: u32,
    pixels: &[u32],
) -> std::io::Result<()> {
    use std::io::{BufWriter, Write};

    // BMP stores uncompressed pixels in BGRA byte order. A negative height puts the first row at the top.
    let mut output = BufWriter::new(std::fs::File::create(path)?);
    let bytes = width * height * 4;
    output.write_all(b"BM")?;
    for field in [54 + bytes, 0, 54, 40, width, (-(height as i32)) as u32] {
        output.write_all(&field.to_le_bytes())?;
    }
    output.write_all(&[1, 0, 32, 0])?;
    for field in [0u32, bytes, 0, 0, 0, 0] {
        output.write_all(&field.to_le_bytes())?;
    }
    for pixel in pixels {
        output.write_all(&pixel.to_le_bytes())?;
    }
    output.flush()
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn main() {}
