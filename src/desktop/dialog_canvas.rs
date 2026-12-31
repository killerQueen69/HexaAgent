//! Reusable HiDPI canvas with native vector font rendering for HexaAgent dialogs.
use ab_glyph::{Font, PxScale, ScaleFont, point};
use font8x8::UnicodeFonts;
use serde::{Deserialize, Serialize};
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
use std::path::Path;
use std::{
    borrow::Cow,
    cell::RefCell,
    fs,
    ptr::NonNull,
    sync::Arc,
    time::{Duration, Instant},
};
use tao::{
    dpi::PhysicalSize,
    event::KeyEvent,
    keyboard::{KeyCode, ModifiersState},
    window::Theme,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub const fn resolve(self, system: Theme) -> Theme {
        match self {
            Self::System => system,
            Self::Light => Theme::Light,
            Self::Dark => Theme::Dark,
        }
    }

    pub const fn window_override(self) -> Option<Theme> {
        match self {
            Self::System => None,
            Self::Light => Some(Theme::Light),
            Self::Dark => Some(Theme::Dark),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SwitchColors {
    on: u32,
    on_hover: u32,
    on_pressed: u32,
    on_knob: u32,
    off_fill: u32,
    off_hover: u32,
    off_border: Option<u32>,
    off_knob: u32,
    knob_ring: Option<u32>,
}

#[cfg(windows)]
fn color_luma(color: u32) -> f32 {
    let r = ((color >> 16) & 0xff) as f32 / 255.0;
    let g = ((color >> 8) & 0xff) as f32 / 255.0;
    let b = (color & 0xff) as f32 / 255.0;
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

#[cfg(target_os = "macos")]
pub(super) fn macos_accent_color(dark: bool) -> u32 {
    macos_accent_rgb(macos_accent_code(), dark)
}

#[cfg(target_os = "macos")]
fn macos_accent_code() -> Option<isize> {
    use objc2_foundation::{NSString, NSUserDefaults};
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = NSString::from_str("AppleAccentColor");
    defaults
        .objectForKey(&key)
        .map(|_| defaults.integerForKey(&key))
}

#[cfg(target_os = "macos")]
fn macos_accent_rgb(code: Option<isize>, dark: bool) -> u32 {
    match (code, dark) {
        (Some(-1), false) => 0x8e8e93, // Graphite
        (Some(-1), true) => 0x98989d,
        (Some(0), false) => 0xff3b30, // Red
        (Some(0), true) => 0xff453a,
        (Some(1), false) => 0xff9500, // Orange
        (Some(1), true) => 0xff9f0a,
        (Some(2), false) => 0xe5a900, // Yellow (HIG contrast-safe)
        (Some(2), true) => 0xffd60a,
        (Some(3), false) => 0x34c759, // Green
        (Some(3), true) => 0x30d158,
        (Some(5), false) => 0xaf52de, // Purple
        (Some(5), true) => 0xbf5af2,
        (Some(6), false) => 0xff2d55, // Pink
        (Some(6), true) => 0xff375f,
        (_, false) => 0x007aff, // System Blue (default NSSwitch)
        (_, true) => 0x0a84ff,
    }
}

#[cfg(windows)]
pub(super) fn windows_accent_color(dark: bool) -> u32 {
    let base = windows_accent_rgb().unwrap_or(if dark { 0x4cc2ff } else { 0x0067c0 });
    if dark && color_luma(base) < 0.42 {
        mix_color(base, 0xffffff, 0.36)
    } else if !dark && color_luma(base) > 0.65 {
        mix_color(base, 0x000000, 0.25)
    } else {
        base
    }
}

#[cfg(windows)]
fn windows_accent_rgb() -> Option<u32> {
    use windows::{
        Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        core::w,
    };
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: `value` and `size` are valid stack pointers for a 4-byte REG_DWORD output.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\DWM"),
            w!("AccentColor"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if status.is_ok() {
        // DWM AccentColor is stored as 0xAABBGGRR.
        let r = value & 0xff;
        let g = (value >> 8) & 0xff;
        let b = (value >> 16) & 0xff;
        Some((r << 16) | (g << 8) | b)
    } else {
        None
    }
}

fn native_switch_colors(pal: Palette) -> SwitchColors {
    #[cfg(target_os = "macos")]
    {
        let on = macos_accent_rgb(macos_accent_code(), pal.dark);
        let (on_hover, on_pressed) = if pal.dark {
            (mix_color(on, 0xffffff, 0.14), mix_color(on, 0x000000, 0.16))
        } else {
            (mix_color(on, 0x000000, 0.08), mix_color(on, 0x000000, 0.18))
        };
        if pal.dark {
            SwitchColors {
                on,
                on_hover,
                on_pressed,
                on_knob: 0xffffff,
                off_fill: 0x39393d,
                off_hover: 0x48484a,
                off_border: Some(0x525256),
                off_knob: 0xffffff,
                knob_ring: Some(0x262629),
            }
        } else {
            SwitchColors {
                on,
                on_hover,
                on_pressed,
                on_knob: 0xffffff,
                off_fill: 0xd1d1d6,
                off_hover: 0xc5c5cb,
                off_border: Some(0xc2c2c8),
                off_knob: 0xffffff,
                knob_ring: Some(0xbebec4),
            }
        }
    }
    #[cfg(windows)]
    {
        let base = windows_accent_rgb().unwrap_or(if pal.dark { 0x4cc2ff } else { 0x0067c0 });
        let on = if pal.dark && color_luma(base) < 0.42 {
            mix_color(base, 0xffffff, 0.36)
        } else if !pal.dark && color_luma(base) > 0.65 {
            mix_color(base, 0x000000, 0.25)
        } else {
            base
        };
        let (on_hover, on_pressed) = if pal.dark {
            (mix_color(on, 0x000000, 0.08), mix_color(on, 0x000000, 0.18))
        } else {
            (mix_color(on, 0xffffff, 0.10), mix_color(on, 0x000000, 0.14))
        };
        let on_knob = if color_luma(on) > 0.55 {
            0x111111
        } else {
            0xffffff
        };
        if pal.dark {
            SwitchColors {
                on,
                on_hover,
                on_pressed,
                on_knob,
                off_fill: pal.surface,
                off_hover: pal.surface_hover,
                off_border: Some(0x9e9e9e),
                off_knob: 0xcfcfcf,
                knob_ring: None,
            }
        } else {
            SwitchColors {
                on,
                on_hover,
                on_pressed,
                on_knob,
                off_fill: pal.surface,
                off_hover: pal.secondary,
                off_border: Some(0x8a8a8a),
                off_knob: 0x5c5c5c,
                knob_ring: None,
            }
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        // GNOME / Adwaita native GtkSwitch styling.
        let on = 0x3584e4;
        let on_hover = 0x4a90e8;
        let on_pressed = 0x2873ce;
        if pal.dark {
            SwitchColors {
                on,
                on_hover,
                on_pressed,
                on_knob: 0xffffff,
                off_fill: 0x47474b,
                off_hover: 0x55555a,
                off_border: Some(0x5c5c62),
                off_knob: 0xf4f4f6,
                knob_ring: Some(0x2a2a2e),
            }
        } else {
            SwitchColors {
                on,
                on_hover,
                on_pressed,
                on_knob: 0xffffff,
                off_fill: 0xd5d5d8,
                off_hover: 0xc7c7cc,
                off_border: Some(0xc0c0c6),
                off_knob: 0xffffff,
                knob_ring: Some(0xb8b8be),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub dark: bool,
    pub background: u32,
    pub surface: u32,
    pub surface_hover: u32,
    pub ink: u32,
    pub muted: u32,
    pub border: u32,
    pub border_strong: u32,
    pub focus: u32,
    pub focus_hover: u32,
    pub focus_pressed: u32,
    pub accent_bg: u32,
    pub selection: u32,
    pub secondary: u32,
    pub secondary_hover: u32,
    pub secondary_pressed: u32,
    pub disabled_bg: u32,
    pub disabled_ink: u32,
    pub danger_bg: u32,
    pub danger_hover: u32,
    pub danger_pressed: u32,
    pub danger_border: u32,
    pub danger_ink: u32,
    pub success: u32,
    pub success_bg: u32,
    pub error: u32,
    pub muted_bg: u32,
    pub on_primary: u32,
}

impl Palette {
    pub const LIGHT: Self = Self {
        dark: false,
        background: 0xf4f6f9,
        surface: 0xffffff,
        surface_hover: 0xf8fafc,
        ink: 0x111827,
        muted: 0x556070,
        border: 0xdbe1ea,
        border_strong: 0xbac5d4,
        focus: 0x2563eb,
        focus_hover: 0x1d4ed8,
        focus_pressed: 0x1e40af,
        accent_bg: 0xeaf1ff,
        selection: 0xcfe1ff,
        secondary: 0xe8edf4,
        secondary_hover: 0xdbe3ee,
        secondary_pressed: 0xcbd5e3,
        disabled_bg: 0xedf0f5,
        disabled_ink: 0x7b8697,
        danger_bg: 0xfef2f2,
        danger_hover: 0xfde2e1,
        danger_pressed: 0xfbd0ce,
        danger_border: 0xf5c2bf,
        danger_ink: 0xa61b1b,
        success: 0x157347,
        success_bg: 0xe7f6ee,
        error: 0xb42318,
        muted_bg: 0xebeff5,
        on_primary: 0xffffff,
    };

    pub const DARK: Self = Self {
        dark: true,
        background: 0x12161d,
        surface: 0x1b212c,
        surface_hover: 0x222a38,
        ink: 0xf1f5f9,
        muted: 0x9aa6b8,
        border: 0x2c3545,
        border_strong: 0x414e65,
        focus: 0x3b82f6,
        focus_hover: 0x60a5fa,
        focus_pressed: 0x2563eb,
        accent_bg: 0x1a2c4a,
        selection: 0x243e6b,
        secondary: 0x252e3d,
        secondary_hover: 0x2f3a4d,
        secondary_pressed: 0x39475e,
        disabled_bg: 0x1d2430,
        disabled_ink: 0x667285,
        danger_bg: 0x351c1e,
        danger_hover: 0x482327,
        danger_pressed: 0x592a2f,
        danger_border: 0x6f3338,
        danger_ink: 0xfca5a5,
        success: 0x4ade80,
        success_bg: 0x163124,
        error: 0xf87171,
        muted_bg: 0x232b38,
        on_primary: 0xffffff,
    };

    pub const fn for_theme(theme: Theme) -> Self {
        match theme {
            Theme::Dark => Self::DARK,
            _ => Self::LIGHT,
        }
    }
}

#[allow(dead_code)]
pub mod palette {
    use super::Palette;
    pub const BACKGROUND: u32 = Palette::LIGHT.background;
    pub const INK: u32 = Palette::LIGHT.ink;
    pub const BORDER: u32 = Palette::LIGHT.border;
    pub const FOCUS: u32 = Palette::LIGHT.focus;
    pub const FIELD: u32 = Palette::LIGHT.surface;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
    Destructive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ControlState {
    pub hovered: bool,
    pub pressed: bool,
    pub focused: bool,
    pub disabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageTone {
    Muted,
    Success,
    Error,
}

impl MessageTone {
    pub const fn color(self, palette: Palette) -> u32 {
        match self {
            Self::Muted => palette.muted,
            Self::Success => palette.success,
            Self::Error => palette.error,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeTone {
    Success,
    Warning,
    Error,
    Accent,
    Muted,
}

impl BadgeTone {
    /// Returns (fill, border, dot, dot_halo, key_fg, value_fg).
    /// All text pairs meet >= 4.5:1 contrast in both light and dark themes.
    pub(super) const fn colors(self, dark: bool) -> (u32, u32, u32, Option<u32>, u32, u32) {
        if dark {
            match self {
                Self::Success => (
                    0x142c21,
                    0x24563d,
                    0x4ade80,
                    Some(0x1b4330),
                    0x86c7a3,
                    0x86efac,
                ),
                Self::Warning => (
                    0x2f2414,
                    0x5c441c,
                    0xfbbf24,
                    Some(0x453418),
                    0xd4b277,
                    0xfde68a,
                ),
                Self::Error => (
                    0x331a1c,
                    0x672f34,
                    0xf87171,
                    Some(0x4a2226),
                    0xd99c9a,
                    0xfca5a5,
                ),
                Self::Accent => (
                    0x172742,
                    0x2b4a7d,
                    0x60a5fa,
                    Some(0x1f3860),
                    0x93b4e5,
                    0x93c5fd,
                ),
                Self::Muted => (0x212835, 0x354054, 0x7b879c, None, 0x9aa6b8, 0xcbd5e1),
            }
        } else {
            match self {
                Self::Success => (
                    0xedf8f2,
                    0xbbe4cd,
                    0x16a34a,
                    Some(0xc8eed8),
                    0x36674f,
                    0x0f5735,
                ),
                Self::Warning => (
                    0xfef7ea,
                    0xf2d39c,
                    0xd97706,
                    Some(0xfce3b6),
                    0x7a5526,
                    0x854d0e,
                ),
                Self::Error => (
                    0xfef1f0,
                    0xf6c2be,
                    0xdc2626,
                    Some(0xfbd3d0),
                    0x863b36,
                    0x9f1d14,
                ),
                Self::Accent => (
                    0xedf4ff,
                    0xbfd7fe,
                    0x2563eb,
                    Some(0xcde0ff),
                    0x3b588f,
                    0x1d4ed8,
                ),
                Self::Muted => (0xf2f4f8, 0xd7dee8, 0x8a96a8, None, 0x596577, 0x334155),
            }
        }
    }
}

pub const TOGGLE_W: u32 = 44;
pub const TOGGLE_H: u32 = 24;

pub fn hit_test(bounds: [u32; 4], x: f64, y: f64) -> bool {
    let [left, top, width, height] = bounds;
    (f64::from(left)..f64::from(left + width)).contains(&x)
        && (f64::from(top)..f64::from(top + height)).contains(&y)
}

pub fn logical_cursor(
    cursor: (f64, f64),
    size: PhysicalSize<u32>,
    logical_w: u32,
    logical_h: u32,
) -> (f64, f64) {
    (
        cursor.0 * f64::from(logical_w) / f64::from(size.width.max(1)),
        cursor.1 * f64::from(logical_h) / f64::from(size.height.max(1)),
    )
}

pub(super) fn mix_color(a: u32, b: u32, t: f32) -> u32 {
    let inv = 1.0 - t;
    let r = (((a >> 16) & 0xff) as f32 * inv + ((b >> 16) & 0xff) as f32 * t).round() as u32;
    let g = (((a >> 8) & 0xff) as f32 * inv + ((b >> 8) & 0xff) as f32 * t).round() as u32;
    let bl = ((a & 0xff) as f32 * inv + (b & 0xff) as f32 * t).round() as u32;
    (r.min(255) << 16) | (g.min(255) << 8) | bl.min(255)
}

// macOS & Linux: canvas pixels (~2-8 MB at 1x/2x) live in anonymous mmaps so
// they return to the OS on drop instead of raising glibc's dynamic mmap
// threshold or staying dirty and cached in malloc.
#[cfg(any(target_os = "macos", target_os = "linux"))]
struct Pixels {
    ptr: *mut u32,
    len: usize,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
// SAFETY: `Pixels` uniquely owns its mapping.
unsafe impl Send for Pixels {}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl std::ops::Deref for Pixels {
    type Target = [u32];
    fn deref(&self) -> &[u32] {
        // SAFETY: `ptr` maps `len` zero-initialised u32s, owned by `self`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl std::ops::DerefMut for Pixels {
    fn deref_mut(&mut self) -> &mut [u32] {
        // SAFETY: as in `deref`, and `&mut self` is exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

#[inline(always)]
fn blend_u8(bg: u32, fr: u32, fg: u32, fb: u32, a: u8) -> u32 {
    let a = u32::from(a);
    let inv = 255 - a;
    let r = fr * a + ((bg >> 16) & 0xff) * inv + 128;
    let g = fg * a + ((bg >> 8) & 0xff) * inv + 128;
    let b = fb * a + (bg & 0xff) * inv + 128;
    (((r + (r >> 8)) >> 8) << 16) | (((g + (g >> 8)) >> 8) << 8) | ((b + (b >> 8)) >> 8)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Drop for Pixels {
    fn drop(&mut self) {
        if self.len > 0 {
            // SAFETY: unmaps exactly the region mapped in `new_pixels`.
            unsafe { libc::munmap(self.ptr.cast(), self.len * 4) };
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn new_pixels(len: usize, fill: u32) -> Pixels {
    if len == 0 {
        return Pixels {
            ptr: NonNull::dangling().as_ptr(),
            len: 0,
        };
    }
    // SAFETY: anonymous private mapping; failure is checked below.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len * 4,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert!(ptr != libc::MAP_FAILED, "canvas mmap failed");
    let mut pixels = Pixels {
        ptr: ptr.cast(),
        len,
    };
    if fill != 0 {
        pixels.fill(fill);
    }
    pixels
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
type Pixels = Vec<u32>;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn new_pixels(len: usize, fill: u32) -> Pixels {
    vec![fill; len]
}

pub const BODY_PX: f32 = 14.5;
pub const SMALL_PX: f32 = 13.0;
pub const HEADING_PX: f32 = 22.0;

// macOS & Linux: system fonts are mmapped read-only and never unmapped, so they
// cost clean shared file pages instead of dirty, malloc-cached heap.
#[cfg(any(target_os = "macos", target_os = "linux"))]
type Face = ab_glyph::FontRef<'static>;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
type Face = ab_glyph::FontVec;

struct Fonts {
    regular: Arc<Face>,
    bold: Option<Arc<Face>>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn map_font(path: &'static str) -> Option<&'static [u8]> {
    use std::{collections::HashMap, os::fd::AsRawFd, sync::Mutex};
    static MAPS: Mutex<Option<HashMap<&'static str, usize>>> = Mutex::new(None);
    let mut maps = MAPS.lock().ok()?;
    let maps = maps.get_or_insert_default();
    let len = fs::metadata(path).ok()?.len() as usize;
    let addr = match maps.get(path) {
        Some(addr) => *addr,
        None => {
            let file = fs::File::open(path).ok()?;
            // SAFETY: read-only private mapping of a system file; never unmapped.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_PRIVATE,
                    file.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return None;
            }
            maps.insert(path, ptr as usize);
            ptr as usize
        }
    };
    // SAFETY: mapping lives for the process lifetime and is `len` bytes long.
    Some(unsafe { std::slice::from_raw_parts(addr as *const u8, len) })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn load_font_file(path: &'static str) -> Option<Face> {
    Face::try_from_slice(map_font(path)?).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn load_font_file(path: &Path) -> Option<Face> {
    let bytes = fs::read(path).ok()?;
    Face::try_from_vec(bytes).ok()
}

fn load_system_fonts() -> Option<Fonts> {
    #[cfg(target_os = "macos")]
    {
        use ab_glyph::VariableFont;
        const SFNS: &str = "/System/Library/Fonts/SFNS.ttf";
        if let Some(mut regular) = load_font_file(SFNS) {
            regular.set_variation(b"wght", 400.0);
            let bold = load_font_file(SFNS).map(|mut f| {
                f.set_variation(b"wght", 600.0);
                f
            });
            return Some(Fonts {
                regular: Arc::new(regular),
                bold: bold.map(Arc::new),
            });
        }
        if let Some(regular) = load_font_file("/System/Library/Fonts/Supplemental/Arial.ttf") {
            let bold = load_font_file("/System/Library/Fonts/Supplemental/Arial Bold.ttf");
            return Some(Fonts {
                regular: Arc::new(regular),
                bold: bold.map(Arc::new),
            });
        }
    }
    #[cfg(windows)]
    {
        let root = std::env::var_os("WINDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
            .join("Fonts");
        for (reg, bld) in [
            ("segoeui.ttf", "segoeuib.ttf"),
            ("arial.ttf", "arialbd.ttf"),
        ] {
            if let Some(regular) = load_font_file(&root.join(reg)) {
                let bold = load_font_file(&root.join(bld));
                return Some(Fonts {
                    regular: Arc::new(regular),
                    bold: bold.map(Arc::new),
                });
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let candidates = [
            (
                "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            ),
            (
                "/usr/share/fonts/TTF/DejaVuSans.ttf",
                "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
            ),
            (
                "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
                "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
            ),
            (
                "/usr/share/fonts/liberation-sans/LiberationSans-Regular.ttf",
                "/usr/share/fonts/liberation-sans/LiberationSans-Bold.ttf",
            ),
            (
                "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
                "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
            ),
            (
                "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
                "/usr/share/fonts/truetype/ubuntu/Ubuntu-B.ttf",
            ),
        ];
        for (reg, bld) in candidates {
            if let Some(regular) = load_font_file(reg) {
                let bold = load_font_file(bld);
                return Some(Fonts {
                    regular: Arc::new(regular),
                    bold: bold.map(Arc::new),
                });
            }
        }
    }
    None
}

thread_local! {
    static FONTS: RefCell<Option<Option<Fonts>>> = const { RefCell::new(None) };
}

fn font_for(bold: bool) -> Option<Arc<Face>> {
    FONTS.with_borrow_mut(|cache| {
        let fonts = cache.get_or_insert_with(load_system_fonts).as_ref()?;
        Some(Arc::clone(if bold {
            fonts.bold.as_ref().unwrap_or(&fonts.regular)
        } else {
            &fonts.regular
        }))
    })
}

fn system_fonts_available() -> bool {
    FONTS.with_borrow_mut(|cache| cache.get_or_insert_with(load_system_fonts).is_some())
}

pub(super) fn clear_system_fonts() {
    FONTS.with_borrow_mut(|cache| *cache = None);
    GLYPHS.with_borrow_mut(|cache| *cache = std::collections::HashMap::new());
}

#[derive(PartialEq, Eq, Hash, Clone, Copy)]
struct GlyphKey {
    bold: bool,
    ch: char,
    size: u32,
    fx: u8,
    fy: u8,
}

/// Coverage bitmap for one glyph, rasterised at a quarter-pixel subposition.
struct GlyphBitmap {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    cov: Vec<u8>,
}

/// Bounds the cache; cleared wholesale when exceeded or when dialogs close.
const GLYPH_CACHE_MAX: usize = 512;

thread_local! {
    static GLYPHS: RefCell<std::collections::HashMap<GlyphKey, Option<Arc<GlyphBitmap>>>> =
        RefCell::new(std::collections::HashMap::new());
}

fn cached_glyph(
    key: GlyphKey,
    font: &Face,
    scale: PxScale,
    id: ab_glyph::GlyphId,
) -> Option<Arc<GlyphBitmap>> {
    GLYPHS.with_borrow_mut(|cache| {
        if let Some(hit) = cache.get(&key) {
            return hit.clone();
        }
        if cache.len() >= GLYPH_CACHE_MAX {
            cache.clear();
        }
        let origin = point(f32::from(key.fx) / 4.0, f32::from(key.fy) / 4.0);
        let bitmap = font
            .outline_glyph(id.with_scale_and_position(scale, origin))
            .map(|outlined| {
                let b = outlined.px_bounds();
                let (w, h) = (b.width() as u32 + 1, b.height() as u32 + 1);
                let mut cov = vec![0u8; (w * h) as usize];
                outlined.draw(|dx, dy, c| {
                    if dx < w && dy < h {
                        cov[(dy * w + dx) as usize] = (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    }
                });
                Arc::new(GlyphBitmap {
                    x: b.min.x as i32,
                    y: b.min.y as i32,
                    w,
                    h,
                    cov,
                })
            });
        cache.insert(key, bitmap.clone());
        bitmap
    })
}

fn px_scale(font: &Face, size_px: f32) -> PxScale {
    let scale = font
        .units_per_em()
        .map_or(size_px, |upem| size_px * font.height_unscaled() / upem);
    PxScale::from(scale)
}

fn line_height(size_px: f32, bold: bool) -> u32 {
    let Some(font) = font_for(bold) else {
        return if size_px >= 16.0 { 16 } else { 8 };
    };
    let scaled = font.as_scaled(px_scale(&font, size_px));
    (scaled.ascent() - scaled.descent()).round().max(1.0) as u32
}

pub fn measure_text(value: &str, size_px: f32, bold: bool) -> u32 {
    measure_text_f32(value, size_px, bold).ceil() as u32
}

pub fn measure_text_f32(value: &str, size_px: f32, bold: bool) -> f32 {
    let Some(font) = font_for(bold) else {
        let scale = if size_px >= 16.0 { 2.0 } else { 1.0 };
        return value.chars().count() as f32 * 8.0 * scale;
    };
    let scaled = font.as_scaled(px_scale(&font, size_px));
    let mut width = 0.0f32;
    let mut prev = None;
    for ch in value.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(prev_id) = prev {
            width += scaled.kern(prev_id, id);
        }
        width += scaled.h_advance(id);
        prev = Some(id);
    }
    width
}

pub fn fit_text_px<'a>(value: &'a str, max_width: u32, size_px: f32, bold: bool) -> Cow<'a, str> {
    if measure_text(value, size_px, bold) <= max_width {
        return Cow::Borrowed(value);
    }
    let ellipsis = "...";
    let ellipsis_w = measure_text_f32(ellipsis, size_px, bold);
    let budget = (max_width as f32 - ellipsis_w).max(0.0);
    let Some(font) = font_for(bold) else {
        let scale = if size_px >= 16.0 { 16 } else { 8 };
        return Cow::Owned(fit_text(value, (max_width / scale) as usize));
    };
    let scaled = font.as_scaled(px_scale(&font, size_px));
    let mut out = String::new();
    let mut width = 0.0f32;
    let mut prev = None;
    for ch in value.chars() {
        let id = scaled.glyph_id(ch);
        let kern = prev.map_or(0.0, |p| scaled.kern(p, id));
        let adv = scaled.h_advance(id);
        if width + kern + adv > budget {
            break;
        }
        width += kern + adv;
        out.push(ch);
        prev = Some(id);
    }
    out.push_str(ellipsis);
    Cow::Owned(out)
}

pub fn column_at_px(value: &str, px: f32, size_px: f32) -> usize {
    if px <= 0.0 {
        return 0;
    }
    let Some(font) = font_for(false) else {
        return (px / 8.0).round() as usize;
    };
    let scaled = font.as_scaled(px_scale(&font, size_px));
    let mut width = 0.0f32;
    let mut prev = None;
    for (index, ch) in value.chars().enumerate() {
        let id = scaled.glyph_id(ch);
        let kern = prev.map_or(0.0, |p| scaled.kern(p, id));
        let adv = scaled.h_advance(id);
        if px < width + kern + adv * 0.5 {
            return index;
        }
        width += kern + adv;
        prev = Some(id);
    }
    value.chars().count()
}

pub fn button_width(label: &str, pad: u32) -> u32 {
    measure_text(label, BODY_PX, true) + pad
}

#[derive(Default)]
pub(super) struct TextEdit {
    caret: usize,
    offset: usize,
    pub(super) selected: bool,
}

impl TextEdit {
    pub(super) fn at_end(value: &str) -> Self {
        Self {
            caret: value.chars().count(),
            ..Self::default()
        }
    }

    fn start(&self, columns: usize) -> usize {
        self.offset
            .clamp(self.caret.saturating_sub(columns - 1), self.caret)
    }

    pub(super) fn place(&mut self, len: usize, column: usize, columns: usize) {
        self.offset = self.start(columns);
        self.caret = (self.offset + column.min(columns - 1)).min(len);
        self.selected = false;
    }

    pub(super) fn visible(&mut self, value: &str, columns: usize, masked: bool) -> (String, u32) {
        self.offset = self.start(columns);
        let text = value
            .chars()
            .skip(self.offset)
            .take(columns)
            .map(|c| if masked { '*' } else { c })
            .collect();
        (text, (self.caret - self.offset) as u32)
    }

    pub(super) fn key(
        &mut self,
        value: &mut String,
        event: &KeyEvent,
        modifiers: ModifiersState,
        max_bytes: usize,
        masked: bool,
    ) -> Result<bool, &'static str> {
        let command = modifiers.control_key() || modifiers.super_key();
        let word_mod = if cfg!(target_os = "macos") {
            modifiers.alt_key()
        } else {
            modifiers.control_key()
        };
        match event.physical_key {
            KeyCode::KeyA if command => {
                self.selected = true;
                Ok(false)
            }
            KeyCode::KeyC if command => {
                if !masked && !value.is_empty() {
                    let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(value.clone()));
                }
                Ok(false)
            }
            KeyCode::KeyX if command => {
                if !masked && !value.is_empty() {
                    let _ = arboard::Clipboard::new().and_then(|mut c| c.set_text(value.clone()));
                    value.clear();
                    *self = Self::default();
                    return Ok(true);
                }
                Ok(false)
            }
            KeyCode::KeyV if command => self.paste(value, max_bytes),
            KeyCode::ArrowLeft if modifiers.super_key() => Ok(self.edit(value, KeyCode::Home)),
            KeyCode::ArrowRight if modifiers.super_key() => Ok(self.edit(value, KeyCode::End)),
            KeyCode::ArrowLeft if word_mod => {
                self.selected = false;
                self.caret = prev_word_boundary(value, self.caret);
                Ok(false)
            }
            KeyCode::ArrowRight if word_mod => {
                self.selected = false;
                self.caret = next_word_boundary(value, self.caret);
                Ok(false)
            }
            KeyCode::Backspace if word_mod => {
                if self.selected {
                    return Ok(self.edit(value, KeyCode::Backspace));
                }
                let start = prev_word_boundary(value, self.caret);
                if start < self.caret {
                    value.drain(byte_index(value, start)..byte_index(value, self.caret));
                    self.caret = start;
                    return Ok(true);
                }
                Ok(false)
            }
            key @ (KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::ArrowLeft
            | KeyCode::ArrowRight
            | KeyCode::Home
            | KeyCode::End) => Ok(self.edit(value, key)),
            _ if !command => self.insert(value, event.text.unwrap_or_default(), max_bytes),
            _ => Ok(false),
        }
    }

    pub(super) fn paste(
        &mut self,
        value: &mut String,
        max_bytes: usize,
    ) -> Result<bool, &'static str> {
        let text = arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.get_text())
            .map_err(|_| "Clipboard has no readable text.")?;
        self.insert(value, &text, max_bytes)
    }

    fn insert(
        &mut self,
        value: &mut String,
        text: &str,
        max_bytes: usize,
    ) -> Result<bool, &'static str> {
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        if text.is_empty() {
            return Ok(false);
        }
        let len = if self.selected { 0 } else { value.len() };
        if len + text.len() > max_bytes {
            return Err("Field is too long.");
        }
        if self.selected {
            value.clear();
            *self = Self::default();
        }
        value.insert_str(byte_index(value, self.caret), &text);
        self.caret += text.chars().count();
        Ok(true)
    }

    fn edit(&mut self, value: &mut String, key: KeyCode) -> bool {
        let last = value.chars().count();
        if std::mem::take(&mut self.selected) {
            match key {
                KeyCode::Backspace | KeyCode::Delete => {
                    value.clear();
                    self.caret = 0;
                    return last != 0;
                }
                KeyCode::ArrowLeft | KeyCode::Home => self.caret = 0,
                _ => self.caret = last,
            }
            return false;
        }
        let previous = self.caret.saturating_sub(1);
        let next = (self.caret + 1).min(last);
        match key {
            KeyCode::Backspace if previous != self.caret => {
                value.drain(byte_index(value, previous)..byte_index(value, self.caret));
                self.caret = previous;
                return true;
            }
            KeyCode::Delete if next != self.caret => {
                value.drain(byte_index(value, self.caret)..byte_index(value, next));
                return true;
            }
            KeyCode::ArrowLeft => self.caret = previous,
            KeyCode::ArrowRight => self.caret = next,
            KeyCode::Home => self.caret = 0,
            KeyCode::End => self.caret = last,
            _ => {}
        }
        false
    }
}

fn byte_index(value: &str, column: usize) -> usize {
    value
        .char_indices()
        .nth(column)
        .map_or(value.len(), |(index, _)| index)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn prev_word_boundary(value: &str, caret: usize) -> usize {
    let chars: Vec<char> = value.chars().collect();
    let mut i = caret.min(chars.len());
    while i > 0 && !is_word_char(chars[i - 1]) {
        i -= 1;
    }
    while i > 0 && is_word_char(chars[i - 1]) {
        i -= 1;
    }
    i
}

fn next_word_boundary(value: &str, caret: usize) -> usize {
    let chars: Vec<char> = value.chars().collect();
    let mut i = caret.min(chars.len());
    while i < chars.len() && is_word_char(chars[i]) {
        i += 1;
    }
    while i < chars.len() && !is_word_char(chars[i]) {
        i += 1;
    }
    i
}

pub fn fit_text(value: &str, columns: usize) -> String {
    if value.chars().count() <= columns {
        value.into()
    } else {
        let prefix: String = value.chars().take(columns.saturating_sub(3)).collect();
        format!("{prefix}...")
    }
}

pub struct Canvas {
    logical_width: u32,
    logical_height: u32,
    width: u32,
    height: u32,
    pixels: Pixels,
    target: Option<(NonNull<u32>, usize)>,
    background: u32,
    palette: Palette,
    switch_colors: SwitchColors,
    clip_y: Option<(u32, u32)>,
}

impl Canvas {
    pub fn new(width: u32, height: u32, background: u32) -> Self {
        let palette = Palette::LIGHT;
        Self {
            logical_width: width.max(1),
            logical_height: height.max(1),
            width,
            height,
            pixels: new_pixels(0, 0),
            target: None,
            background,
            palette,
            switch_colors: native_switch_colors(palette),
            clip_y: None,
        }
    }

    /// Paint directly into `buffer` (e.g. a `softbuffer::Buffer`), skipping internal
    /// pixel allocation and final memcpy. Keeps owned pixel storage empty at rest.
    pub fn render_into<R>(
        &mut self,
        buffer: &mut [u32],
        width: u32,
        height: u32,
        paint: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let expected = (width as usize).saturating_mul(height as usize);
        if expected > 0 && buffer.len() == expected {
            self.width = width;
            self.height = height;
            self.release_pixels();
            self.target = NonNull::new(buffer.as_mut_ptr()).map(|ptr| (ptr, expected));
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| paint(self)));
            self.target = None;
            match res {
                Ok(val) => val,
                Err(payload) => std::panic::resume_unwind(payload),
            }
        } else {
            let val = paint(self);
            self.copy_scaled_to(buffer, width, height);
            self.release_pixels();
            val
        }
    }

    /// Restrict vertical drawing to logical `[top, bottom)` pixels.
    pub fn set_clip_y(&mut self, range: Option<(u32, u32)>) {
        self.clip_y = range;
    }

    fn physical_clip_y(&self) -> (u32, u32) {
        match self.clip_y {
            Some((top, bottom)) => {
                let sy = self.scale_y();
                let y0 = ((top as f32) * sy).round().clamp(0.0, self.height as f32) as u32;
                let y1 = ((bottom as f32) * sy)
                    .round()
                    .clamp(0.0, self.height as f32) as u32;
                (y0, y1)
            }
            None => (0, self.height),
        }
    }

    pub fn set_palette(&mut self, palette: Palette) {
        self.palette = palette;
        self.switch_colors = native_switch_colors(palette);
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.palette = Palette::for_theme(theme);
        self.switch_colors = native_switch_colors(self.palette);
    }

    pub fn palette(&self) -> Palette {
        self.palette
    }

    pub fn clear_background(&mut self) {
        self.clear(self.palette.background);
    }

    pub fn resize_surface(
        &mut self,
        logical_width: u32,
        logical_height: u32,
        physical_width: u32,
        physical_height: u32,
    ) {
        self.logical_width = logical_width.max(1);
        self.logical_height = logical_height.max(1);
        if self.width != physical_width || self.height != physical_height {
            self.width = physical_width;
            self.height = physical_height;
            self.target = None;
            self.release_pixels();
        }
    }

    fn scale_x(&self) -> f32 {
        self.width as f32 / self.logical_width as f32
    }

    fn scale_y(&self) -> f32 {
        self.height as f32 / self.logical_height as f32
    }

    /// Drops the pixel store; the next draw reallocates it. Dialogs call this
    /// right after copying a finished frame out, so idle windows hold no canvas.
    pub fn release_pixels(&mut self) {
        self.pixels = new_pixels(0, 0);
    }

    fn px(&mut self) -> &mut [u32] {
        if let Some((ptr, len)) = self.target {
            // SAFETY: `target` is installed only for the duration of `render_into` from
            // an exclusive `&mut [u32]` of length `len`, and `&mut self` prevents aliasing.
            return unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), len) };
        }
        let len = (self.width * self.height) as usize;
        if self.pixels.len() != len {
            self.pixels = new_pixels(len, self.background);
        }
        &mut self.pixels
    }

    pub fn clear(&mut self, color: u32) {
        self.px().fill(color);
    }

    pub fn rect(&mut self, x: u32, y: u32, width: u32, height: u32, color: u32) {
        let sx = self.scale_x();
        let sy = self.scale_y();
        let (cy0, cy1) = self.physical_clip_y();
        let x0 = ((x as f32) * sx).round() as u32;
        let y0 = (((y as f32) * sy).round() as u32).max(cy0);
        let x1 = (((x + width) as f32) * sx).round().min(self.width as f32) as u32;
        let y1 = (((y + height) as f32) * sy).round().min(cy1 as f32) as u32;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let stride = self.width as usize;
        let (x0, x1) = (x0 as usize, x1 as usize);
        let pixels = self.px();
        for yy in y0..y1 {
            let row = yy as usize * stride;
            pixels[row + x0..row + x1].fill(color);
        }
    }

    pub fn rounded_rect(
        &mut self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        radius: u32,
        color: u32,
    ) {
        self.rounded_rect_impl(x, y, width, height, radius, color, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn rounded_rect_impl(
        &mut self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        radius: u32,
        color: u32,
        hollow: Option<[u32; 4]>,
    ) {
        let sx = self.scale_x();
        let sy = self.scale_y();
        let x0 = (x as f32) * sx;
        let y0 = (y as f32) * sy;
        let x1 = ((x + width) as f32) * sx;
        let y1 = ((y + height) as f32) * sy;
        let r = (radius as f32 * sx.min(sy))
            .min((x1 - x0) * 0.5)
            .min((y1 - y0) * 0.5);
        if r <= 0.5 && hollow.is_none() {
            self.rect(x, y, width, height, color);
            return;
        }
        let (cy0, cy1) = self.physical_clip_y();
        let ix0 = x0.floor().max(0.0) as u32;
        let iy0 = (y0.floor().max(0.0) as u32).max(cy0);
        let ix1 = x1.ceil().min(self.width as f32) as u32;
        let iy1 = (y1.ceil().min(self.height as f32) as u32).min(cy1);
        if ix0 >= ix1 || iy0 >= iy1 {
            return;
        }
        let left = x0 + r;
        let right = x1 - r;
        let top = y0 + r;
        let bottom = y1 - r;
        let row_x0 = x0.round().max(0.0) as u32;
        let row_x1 = x1.round().min(self.width as f32) as u32;
        let mid_x0 = (left.ceil().max(ix0 as f32) as u32).min(ix1);
        let mid_x1 = (right.floor().max(mid_x0 as f32) as u32).min(ix1);
        let r_out = r + 0.5;
        let r_out2 = r_out * r_out;
        let r_in = (r - 0.5).max(0.0);
        let r_in2 = r_in * r_in;
        let fr = (color >> 16) & 0xff;
        let fg = (color >> 8) & 0xff;
        let fb = color & 0xff;
        let stride = self.width as usize;
        let pixels = self.px();

        for py in iy0..iy1 {
            let cy = py as f32 + 0.5;
            let dy = if cy < top {
                top - cy
            } else if cy > bottom {
                cy - bottom
            } else {
                0.0
            };
            let row = py as usize * stride;
            if dy == 0.0 {
                if let Some([hx0, hy0, hx1, hy1]) = hollow
                    && py >= hy0
                    && py < hy1
                {
                    let lx1 = hx0.clamp(row_x0, row_x1) as usize;
                    let rx0 = hx1.clamp(row_x0, row_x1) as usize;
                    pixels[row + row_x0 as usize..row + lx1].fill(color);
                    pixels[row + rx0..row + row_x1 as usize].fill(color);
                } else {
                    pixels[row + row_x0 as usize..row + row_x1 as usize].fill(color);
                }
                continue;
            }
            let dy2 = dy * dy;
            // Left corner arc
            for px in ix0..mid_x0 {
                let dx = left - (px as f32 + 0.5);
                let d2 = dx * dx + dy2;
                if d2 >= r_out2 {
                    continue;
                }
                if d2 <= r_in2 {
                    pixels[row + px as usize] = color;
                } else {
                    let cov = (r_out - d2.sqrt()).clamp(0.0, 1.0);
                    let a = (cov * 255.0 + 0.5) as u8;
                    if a == 255 {
                        pixels[row + px as usize] = color;
                    } else if a != 0 {
                        let i = row + px as usize;
                        pixels[i] = blend_u8(pixels[i], fr, fg, fb, a);
                    }
                }
            }
            // Flat middle span on corner rows
            if mid_x0 < mid_x1 && cy >= y0 && cy <= y1 {
                if let Some([hx0, hy0, hx1, hy1]) = hollow
                    && py >= hy0
                    && py < hy1
                {
                    let lx1 = hx0.clamp(mid_x0, mid_x1) as usize;
                    let rx0 = hx1.clamp(mid_x0, mid_x1) as usize;
                    pixels[row + mid_x0 as usize..row + lx1].fill(color);
                    pixels[row + rx0..row + mid_x1 as usize].fill(color);
                } else {
                    pixels[row + mid_x0 as usize..row + mid_x1 as usize].fill(color);
                }
            }
            // Right corner arc
            for px in mid_x1..ix1 {
                let dx = (px as f32 + 0.5) - right;
                let d2 = dx * dx + dy2;
                if d2 >= r_out2 {
                    continue;
                }
                if d2 <= r_in2 {
                    pixels[row + px as usize] = color;
                } else {
                    let cov = (r_out - d2.sqrt()).clamp(0.0, 1.0);
                    let a = (cov * 255.0 + 0.5) as u8;
                    if a == 255 {
                        pixels[row + px as usize] = color;
                    } else if a != 0 {
                        let i = row + px as usize;
                        pixels[i] = blend_u8(pixels[i], fr, fg, fb, a);
                    }
                }
            }
        }
    }

    pub fn card(&mut self, bounds: [u32; 4], radius: u32, border: u32, fill: u32) {
        let [x, y, width, height] = bounds;
        if width > 2 && height > 2 {
            // Skip filling the inner opaque rectangle on the border pass so card interior
            // pixels are only written once.
            let sx = self.scale_x();
            let sy = self.scale_y();
            let ir = radius.saturating_sub(1) as f32 * sx.min(sy);
            let hx0 = (((x + 1) as f32) * sx + ir).ceil().max(0.0) as u32;
            let hy0 = (((y + 1) as f32) * sy + ir).ceil().max(0.0) as u32;
            let hx1 = (((x + width - 1) as f32) * sx - ir).floor().max(0.0) as u32;
            let hy1 = (((y + height - 1) as f32) * sy - ir).floor().max(0.0) as u32;
            let hollow = (hx0 < hx1 && hy0 < hy1).then_some([hx0, hy0, hx1, hy1]);
            self.rounded_rect_impl(x, y, width, height, radius, border, hollow);
            self.rounded_rect(
                x + 1,
                y + 1,
                width - 2,
                height - 2,
                radius.saturating_sub(1),
                fill,
            );
        } else {
            self.rounded_rect(x, y, width, height, radius, border);
        }
    }

    pub fn text(&mut self, x: u32, y: u32, value: &str, scale: u32, color: u32) {
        if scale >= 2 {
            self.text_sized(x, y, value, HEADING_PX, true, color);
        } else {
            self.text_sized(x, y, value, BODY_PX, false, color);
        }
    }

    pub fn text_bold(&mut self, x: u32, y: u32, value: &str, size_px: f32, color: u32) {
        self.text_sized(x, y, value, size_px, true, color);
    }

    pub fn text_sized(
        &mut self,
        x: u32,
        y: u32,
        value: &str,
        size_px: f32,
        bold: bool,
        color: u32,
    ) {
        if value.is_empty() {
            return;
        }
        let Some(font) = font_for(bold) else {
            let scale = if size_px >= 16.0 { 2 } else { 1 };
            self.bitmap_text(x, y, value, scale, color);
            return;
        };
        let sx = self.scale_x();
        let sy = self.scale_y();
        let scaled = font.as_scaled(px_scale(&font, size_px * sy));
        let mut pen_x = x as f32 * sx;
        let baseline_y = y as f32 * sy + scaled.ascent();
        let (cy0, cy1) = self.physical_clip_y();
        let line_top = (baseline_y - scaled.ascent()).floor() as i32 - 2;
        let line_bot = (baseline_y - scaled.descent()).ceil() as i32 + 2;
        if line_bot <= cy0 as i32 || line_top >= cy1 as i32 {
            return;
        }
        let width = self.width as i32;
        let stride = self.width as usize;
        let (cy0_i, cy1_i) = (cy0 as i32, cy1 as i32);
        let fr = (color >> 16) & 0xff;
        let fg = (color >> 8) & 0xff;
        let fb = color & 0xff;
        let size_bits = (size_px * sy).to_bits();
        let scale = scaled.scale();
        let pixels = self.px();
        let mut prev = None;
        for ch in value.chars() {
            let id = scaled.glyph_id(ch);
            if let Some(prev_id) = prev {
                pen_x += scaled.kern(prev_id, id);
            }
            let advance = scaled.h_advance(id);
            prev = Some(id);
            let (ix, iy) = (pen_x.floor(), baseline_y.floor());
            let key = GlyphKey {
                bold,
                ch,
                size: size_bits,
                fx: ((pen_x - ix) * 4.0) as u8,
                fy: ((baseline_y - iy) * 4.0) as u8,
            };
            pen_x += advance;
            let Some(glyph) = cached_glyph(key, &font, scale, id) else {
                continue;
            };
            let gx = ix as i32 + glyph.x;
            let gy = iy as i32 + glyph.y;
            let gw = glyph.w as i32;
            let gh = glyph.h as i32;
            if gx >= width || gx + gw <= 0 || gy >= cy1_i || gy + gh <= cy0_i {
                continue;
            }
            let dy_start = (cy0_i - gy).max(0) as u32;
            let dy_end = (cy1_i - gy).min(gh) as u32;
            let dx_start = (-gx).max(0) as u32;
            let dx_end = (width - gx).min(gw) as u32;
            for dy in dy_start..dy_end {
                let row = (gy + dy as i32) as usize * stride;
                let cov_row = (dy * glyph.w) as usize;
                for dx in dx_start..dx_end {
                    let cov = glyph.cov[cov_row + dx as usize];
                    if cov == 0 {
                        continue;
                    }
                    let idx = row + (gx + dx as i32) as usize;
                    if cov == 255 {
                        pixels[idx] = color;
                    } else {
                        pixels[idx] = blend_u8(pixels[idx], fr, fg, fb, cov);
                    }
                }
            }
        }
    }

    fn bitmap_text(&mut self, x: u32, y: u32, value: &str, scale: u32, color: u32) {
        for (i, c) in value.chars().enumerate() {
            let xx = x + i as u32 * 8 * scale;
            if xx + 8 * scale > self.logical_width {
                break;
            }
            if let Some(glyph) = font8x8::BASIC_FONTS
                .get(c)
                .or_else(|| font8x8::LATIN_FONTS.get(c))
                .or_else(|| font8x8::BASIC_FONTS.get('?'))
            {
                for (row, bits) in glyph.iter().enumerate() {
                    for col in 0..8u32 {
                        if *bits & (1u8 << col) != 0 {
                            self.rect(
                                xx + col * scale,
                                y + row as u32 * scale,
                                scale,
                                scale,
                                color,
                            );
                        }
                    }
                }
            }
        }
    }

    pub fn button_styled(
        &mut self,
        bounds: [u32; 4],
        label: &str,
        kind: ButtonKind,
        state: ControlState,
    ) {
        let [x, y, width, height] = bounds;
        let pal = self.palette;
        if state.focused && !state.disabled {
            self.focus_ring(bounds, 6);
        }
        let (background, border, ink) = if state.disabled {
            (pal.disabled_bg, Some(pal.border), pal.disabled_ink)
        } else {
            match kind {
                ButtonKind::Primary => {
                    let bg = if state.pressed {
                        pal.focus_pressed
                    } else if state.hovered {
                        pal.focus_hover
                    } else {
                        pal.focus
                    };
                    (bg, None, pal.on_primary)
                }
                ButtonKind::Secondary => {
                    let (bg, bdr) = if state.pressed {
                        (pal.secondary_pressed, pal.border_strong)
                    } else if state.hovered {
                        (pal.secondary_hover, pal.border_strong)
                    } else {
                        (pal.secondary, pal.border)
                    };
                    (bg, Some(bdr), pal.ink)
                }
                ButtonKind::Destructive => {
                    let bg = if state.pressed {
                        pal.danger_pressed
                    } else if state.hovered {
                        pal.danger_hover
                    } else {
                        pal.danger_bg
                    };
                    (bg, Some(pal.danger_border), pal.danger_ink)
                }
            }
        };
        if let Some(bdr) = border {
            self.card([x, y, width, height], 6, bdr, background);
        } else {
            self.rounded_rect(x, y, width, height, 6, background);
        }
        let bold = matches!(kind, ButtonKind::Primary | ButtonKind::Destructive);
        let label_width = measure_text(label, BODY_PX, bold);
        let text_x = x + width.saturating_sub(label_width) / 2;
        let text_y = self.centered_text_y(y, height, BODY_PX, bold, 1);
        self.text_sized(text_x, text_y, label, BODY_PX, bold, ink);
    }

    fn centered_text_y(&self, y: u32, height: u32, size_px: f32, bold: bool, scale: u32) -> u32 {
        if system_fonts_available() {
            y + height.saturating_sub(line_height(size_px, bold)) / 2
        } else {
            y + height.saturating_sub(8 * scale) / 2
        }
    }

    pub fn focus_ring(&mut self, bounds: [u32; 4], radius: u32) {
        let [x, y, width, height] = bounds;
        let pal = self.palette;
        self.rounded_rect(
            x.saturating_sub(2),
            y.saturating_sub(2),
            width + 4,
            height + 4,
            radius + 2,
            pal.focus,
        );
        self.rounded_rect(
            x.saturating_sub(1),
            y.saturating_sub(1),
            width + 2,
            height + 2,
            radius + 1,
            pal.background,
        );
    }

    /// Pill toggle switch centered vertically inside `bounds`, styled to match native OS colors.
    pub fn toggle_switch(&mut self, bounds: [u32; 4], on: bool, state: ControlState) {
        let [bx, by, bw, bh] = bounds;
        let tx = bx + bw.saturating_sub(TOGGLE_W) / 2;
        let ty = by + bh.saturating_sub(TOGGLE_H) / 2;
        let pal = self.palette;
        let sw = self.switch_colors;
        if state.focused && !state.disabled {
            self.focus_ring([tx, ty, TOGGLE_W, TOGGLE_H], TOGGLE_H / 2);
        }
        if state.disabled {
            self.rounded_rect(tx, ty, TOGGLE_W, TOGGLE_H, TOGGLE_H / 2, pal.border);
            self.rounded_rect(
                tx + 1,
                ty + 1,
                TOGGLE_W - 2,
                TOGGLE_H - 2,
                (TOGGLE_H - 2) / 2,
                pal.disabled_bg,
            );
        } else if on {
            let track = if state.pressed {
                sw.on_pressed
            } else if state.hovered {
                sw.on_hover
            } else {
                sw.on
            };
            self.rounded_rect(tx, ty, TOGGLE_W, TOGGLE_H, TOGGLE_H / 2, track);
        } else {
            let fill = if state.hovered || state.pressed {
                sw.off_hover
            } else {
                sw.off_fill
            };
            if let Some(border) = sw.off_border {
                self.rounded_rect(tx, ty, TOGGLE_W, TOGGLE_H, TOGGLE_H / 2, border);
                self.rounded_rect(
                    tx + 1,
                    ty + 1,
                    TOGGLE_W - 2,
                    TOGGLE_H - 2,
                    (TOGGLE_H - 2) / 2,
                    fill,
                );
            } else {
                self.rounded_rect(tx, ty, TOGGLE_W, TOGGLE_H, TOGGLE_H / 2, fill);
            }
        }
        let knob_r = if cfg!(windows) && !on { 7.5f32 } else { 9.0f32 };
        let cy = ty as f32 + TOGGLE_H as f32 * 0.5;
        let cx = if on {
            (tx + TOGGLE_W) as f32 - 3.0 - 9.0
        } else {
            tx as f32 + 3.0 + 9.0
        };
        let knob_color = if state.disabled {
            mix_color(pal.disabled_bg, pal.disabled_ink, 0.45)
        } else if on {
            sw.on_knob
        } else {
            sw.off_knob
        };
        if !state.disabled
            && !on
            && let Some(ring) = sw.knob_ring
        {
            self.circle(cx, cy, knob_r + 0.6, ring);
        }
        self.circle(cx, cy, knob_r, knob_color);
    }

    /// Underline navigation tab item (distinct from action buttons).
    pub fn tab(&mut self, bounds: [u32; 4], label: &str, active: bool, state: ControlState) {
        let [x, y, width, height] = bounds;
        let pal = self.palette;
        if state.focused {
            self.focus_ring(
                [
                    x + 1,
                    y + 1,
                    width.saturating_sub(2),
                    height.saturating_sub(5),
                ],
                5,
            );
        }
        if !active && (state.hovered || state.pressed) {
            let fill = if state.pressed {
                pal.secondary_hover
            } else {
                pal.secondary
            };
            self.rounded_rect(x, y + 2, width, height.saturating_sub(6), 6, fill);
        }
        let ink = if active {
            pal.focus
        } else if state.hovered {
            pal.ink
        } else {
            pal.muted
        };
        let label_w = measure_text(label, BODY_PX, active);
        let text_x = x + width.saturating_sub(label_w) / 2;
        let text_y = self.centered_text_y(y, height.saturating_sub(2), BODY_PX, active, 1);
        self.text_sized(text_x, text_y, label, BODY_PX, active, ink);
        if active {
            self.rounded_rect(
                x + 6,
                y + height.saturating_sub(2),
                width.saturating_sub(12),
                2,
                1,
                pal.focus,
            );
        }
    }

    /// Left-sidebar navigation item with rounded pill highlight.
    pub fn sidebar_item(
        &mut self,
        bounds: [u32; 4],
        label: &str,
        active: bool,
        state: ControlState,
    ) {
        let [x, y, width, height] = bounds;
        let pal = self.palette;
        if state.focused {
            self.focus_ring(bounds, 7);
        }
        if active {
            let fill = if state.hovered {
                mix_color(pal.accent_bg, pal.focus, 0.08)
            } else {
                pal.accent_bg
            };
            self.rounded_rect(x, y, width, height, 7, fill);
        } else if state.hovered || state.pressed {
            let fill = if state.pressed {
                pal.secondary_hover
            } else {
                pal.secondary
            };
            self.rounded_rect(x, y, width, height, 7, fill);
        }
        let ink = if active {
            pal.focus
        } else if state.hovered {
            pal.ink
        } else {
            pal.muted
        };
        let fitted = fit_text_px(label, width.saturating_sub(20), BODY_PX, active);
        let text_y = self.centered_text_y(y, height, BODY_PX, active, 1);
        self.text_sized(x + 10, text_y, &fitted, BODY_PX, active, ink);
    }

    /// Compact selectable filter chip / segmented button (does not compete with Primary CTA).
    pub fn segment(&mut self, bounds: [u32; 4], label: &str, active: bool, state: ControlState) {
        let [x, y, width, height] = bounds;
        let pal = self.palette;
        if state.focused {
            self.focus_ring(bounds, 6);
        }
        let (bg, border, ink) = if active {
            let fill = if state.hovered {
                mix_color(pal.accent_bg, pal.focus, 0.08)
            } else {
                pal.accent_bg
            };
            (fill, pal.focus, pal.focus)
        } else {
            let fill = if state.pressed {
                pal.secondary_hover
            } else if state.hovered {
                pal.surface_hover
            } else {
                pal.surface
            };
            let bdr = if state.hovered {
                pal.border_strong
            } else {
                pal.border
            };
            (fill, bdr, if state.hovered { pal.ink } else { pal.muted })
        };
        self.card(bounds, 6, border, bg);
        let size_px = if height <= 28 { SMALL_PX } else { BODY_PX };
        let label_w = measure_text(label, size_px, active);
        let text_x = x + width.saturating_sub(label_w) / 2;
        let text_y = self.centered_text_y(y, height, size_px, active, 1);
        self.text_sized(text_x, text_y, label, size_px, active, ink);
    }

    /// Horizontal step progress indicator for onboarding flows.
    pub fn step_progress(&mut self, x: u32, y: u32, width: u32, current: u32, total: u32) {
        let pal = self.palette;
        let label = format!("Step {current} of {total}");
        self.text_sized(x, y, &label, SMALL_PX, true, pal.focus);
        let label_w = measure_text(&label, SMALL_PX, true);
        let bar_x = x + label_w + 14;
        let bar_total_w = width.saturating_sub(label_w + 14).min(180);
        if total == 0 || bar_total_w < total * 8 {
            return;
        }
        let gap = 6u32;
        let seg_w = (bar_total_w - gap * (total - 1)) / total;
        let bar_y = y + 6;
        for step in 1..=total {
            let color = if step <= current {
                pal.focus
            } else {
                pal.border
            };
            self.rounded_rect(
                bar_x + (step - 1) * (seg_w + gap),
                bar_y,
                seg_w,
                4,
                2,
                color,
            );
        }
    }

    pub fn footer_divider(&mut self, left: u32, right: u32, y: u32) {
        self.rect(left, y, right.saturating_sub(left), 1, self.palette.border);
    }

    pub fn pill_tone(&mut self, x: u32, y: u32, label: &str, tone: BadgeTone) -> u32 {
        self.pill_tone_interactive(x, y, label, tone, false)
    }

    pub fn pill_tone_interactive(
        &mut self,
        x: u32,
        y: u32,
        label: &str,
        tone: BadgeTone,
        hovered: bool,
    ) -> u32 {
        let (bg, border, _, _, _, fg) = tone.colors(self.palette.dark);
        let height = 24u32;
        let text_w = measure_text(label, SMALL_PX, true);
        let width = text_w + 18;
        self.card(
            [x, y, width, height],
            6,
            if hovered { fg } else { border },
            bg,
        );
        let text_y = self.centered_text_y(y, height, SMALL_PX, true, 1);
        self.text_sized(x + 9, text_y, label, SMALL_PX, true, fg);
        width
    }

    pub fn pill_tone_width(label: &str) -> u32 {
        measure_text(label, SMALL_PX, true) + 18
    }

    pub fn circle(&mut self, cx: f32, cy: f32, radius: f32, color: u32) {
        let sx = self.scale_x();
        let sy = self.scale_y();
        let pcx = cx * sx;
        let pcy = cy * sy;
        let pr = radius * sx.min(sy);
        if pr <= 0.0 {
            return;
        }
        let (cy0, cy1) = self.physical_clip_y();
        let ix0 = (pcx - pr - 1.0).floor().max(0.0) as u32;
        let iy0 = ((pcy - pr - 1.0).floor().max(0.0) as u32).max(cy0);
        let ix1 = (pcx + pr + 1.0).ceil().min(self.width as f32) as u32;
        let iy1 = ((pcy + pr + 1.0).ceil().min(self.height as f32) as u32).min(cy1);
        if ix0 >= ix1 || iy0 >= iy1 {
            return;
        }
        let pr_out = pr + 0.5;
        let pr_out2 = pr_out * pr_out;
        let pr_in = (pr - 0.5).max(0.0);
        let pr_in2 = pr_in * pr_in;
        let fr = (color >> 16) & 0xff;
        let fg = (color >> 8) & 0xff;
        let fb = color & 0xff;
        let stride = self.width as usize;
        let pixels = self.px();
        for py in iy0..iy1 {
            let dy = (py as f32 + 0.5) - pcy;
            let dy2 = dy * dy;
            let row = py as usize * stride;
            for px in ix0..ix1 {
                let dx = (px as f32 + 0.5) - pcx;
                let d2 = dx * dx + dy2;
                if d2 >= pr_out2 {
                    continue;
                }
                if d2 <= pr_in2 {
                    pixels[row + px as usize] = color;
                } else {
                    let cov = (pr_out - d2.sqrt()).clamp(0.0, 1.0);
                    let a = (cov * 255.0 + 0.5) as u8;
                    if a == 255 {
                        pixels[row + px as usize] = color;
                    } else if a != 0 {
                        let i = row + px as usize;
                        pixels[i] = blend_u8(pixels[i], fr, fg, fb, a);
                    }
                }
            }
        }
    }

    pub fn status_badge_width(key: &str, value: &str) -> u32 {
        const BADGE_PX: f32 = 12.5;
        let key_w = measure_text(key, BADGE_PX, false);
        let val_w = measure_text(value, BADGE_PX, true);
        22 + key_w + 5 + val_w + 10
    }

    pub fn status_badge(&mut self, x: u32, y: u32, key: &str, value: &str, tone: BadgeTone) -> u32 {
        const BADGE_PX: f32 = 12.5;
        const HEIGHT: u32 = 28;
        let (bg, border, dot, dot_halo, key_fg, value_fg) = tone.colors(self.palette.dark);
        let key_w = measure_text(key, BADGE_PX, false);
        let width = Self::status_badge_width(key, value);

        self.card([x, y, width, HEIGHT], 7, border, bg);

        let dot_cx = x as f32 + 12.5;
        let dot_cy = y as f32 + HEIGHT as f32 * 0.5;
        if let Some(halo) = dot_halo {
            self.circle(dot_cx, dot_cy, 4.5, halo);
            self.circle(dot_cx, dot_cy, 2.75, dot);
        } else {
            self.circle(dot_cx, dot_cy, 3.2, dot);
            self.circle(dot_cx, dot_cy, 1.7, bg);
        }

        let text_y = self.centered_text_y(y, HEIGHT, BADGE_PX, true, 1);
        let key_x = x + 22;
        self.text_sized(key_x, text_y, key, BADGE_PX, false, key_fg);
        self.text_sized(key_x + key_w + 5, text_y, value, BADGE_PX, true, value_fg);
        width
    }

    /// Standalone value-only status badge (e.g. "Granted" / "Not granted").
    pub fn status_chip_width(value: &str) -> u32 {
        const BADGE_PX: f32 = 12.5;
        22 + measure_text(value, BADGE_PX, true) + 10
    }

    pub fn status_chip(&mut self, x: u32, y: u32, value: &str, tone: BadgeTone) -> u32 {
        const BADGE_PX: f32 = 12.5;
        const HEIGHT: u32 = 28;
        let (bg, border, dot, dot_halo, _, value_fg) = tone.colors(self.palette.dark);
        let width = Self::status_chip_width(value);

        self.card([x, y, width, HEIGHT], 7, border, bg);

        let dot_cx = x as f32 + 12.5;
        let dot_cy = y as f32 + HEIGHT as f32 * 0.5;
        if let Some(halo) = dot_halo {
            self.circle(dot_cx, dot_cy, 4.5, halo);
            self.circle(dot_cx, dot_cy, 2.75, dot);
        } else {
            self.circle(dot_cx, dot_cy, 3.2, dot);
            self.circle(dot_cx, dot_cy, 1.7, bg);
        }

        let text_y = self.centered_text_y(y, HEIGHT, BADGE_PX, true, 1);
        self.text_sized(x + 22, text_y, value, BADGE_PX, true, value_fg);
        width
    }

    pub fn copy_scaled_to(&self, output: &mut [u32], width: u32, height: u32) {
        if self.pixels.len() != (self.width * self.height) as usize {
            return;
        }
        if width == self.width && height == self.height {
            output.copy_from_slice(&self.pixels);
            return;
        }
        for y in 0..height as usize {
            for x in 0..width as usize {
                let sx = x * self.width as usize / width as usize;
                let sy = y * self.height as usize / height as usize;
                output[y * width as usize + x] = self.pixels[sy * self.width as usize + sx];
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn to_rgba(&self) -> (u32, u32, Vec<u8>) {
        let mut rgba = Vec::with_capacity(self.pixels.len() * 4);
        for &px in self.pixels.iter() {
            rgba.push(((px >> 16) & 0xff) as u8);
            rgba.push(((px >> 8) & 0xff) as u8);
            rgba.push((px & 0xff) as u8);
            rgba.push(0xff);
        }
        (self.width, self.height, rgba)
    }
}

#[derive(Default)]
pub(super) struct CaretBlink {
    visible: bool,
    deadline: Option<Instant>,
}

impl CaretBlink {
    pub(super) fn reset(&mut self) {
        self.visible = true;
        self.deadline = None;
    }

    pub(super) fn visible(&self) -> bool {
        self.visible
    }

    pub(super) fn advance(&mut self, active: bool, now: Instant) -> (Option<Instant>, bool) {
        const BLINK: Duration = Duration::from_millis(500);
        let previous = self.visible;
        if active {
            match self.deadline {
                None => {
                    self.visible = true;
                    self.deadline = Some(now + BLINK);
                }
                Some(deadline) if deadline <= now => {
                    self.visible = !self.visible;
                    self.deadline = Some(now + BLINK);
                }
                Some(_) => {}
            }
        } else {
            self.visible = false;
            self.deadline = None;
        }
        (self.deadline, self.visible != previous)
    }
}

const APP_ICON_PNG: &[u8] = include_bytes!("../../assets/hexa-icon.png");

#[cfg(any(windows, target_os = "linux"))]
fn embedded_app_icon() -> Option<tao::window::Icon> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(APP_ICON_PNG));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => bytes
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|rgb| [rgb[0], rgb[1], rgb[2], 255])
            .collect(),
        _ => return None,
    };
    tao::window::Icon::from_rgba(rgba, info.width, info.height).ok()
}

#[cfg(target_os = "macos")]
fn padded_macos_icon_png(raw_png: &[u8]) -> Option<Vec<u8>> {
    // Place full-bleed artwork inside an Apple HIG 824/1024 (~10% per side) transparent margin
    // so unbundled dev runs match standard macOS Dock icon sizing.
    let mut decoder = png::Decoder::new(std::io::Cursor::new(raw_png));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let (src_w, src_h) = (info.width as usize, info.height as usize);
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => bytes
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|rgb| [rgb[0], rgb[1], rgb[2], 255])
            .collect(),
        _ => return None,
    };
    let side = src_w.max(src_h);
    let canvas_side = (side * 1024).div_ceil(824);
    let ox = (canvas_side - src_w) / 2;
    let oy = (canvas_side - src_h) / 2;
    let mut out = vec![0u8; canvas_side * canvas_side * 4];
    for row in 0..src_h {
        let src_start = row * src_w * 4;
        let dst_start = ((oy + row) * canvas_side + ox) * 4;
        out[dst_start..dst_start + src_w * 4]
            .copy_from_slice(&rgba[src_start..src_start + src_w * 4]);
    }
    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, canvas_side as u32, canvas_side as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&out).ok()?;
    }
    Some(encoded)
}

#[cfg(target_os = "macos")]
pub(super) fn disable_macos_autofill() {
    use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};
    use objc2_foundation::{NSDictionary, NSString, NSUserDefaults};

    // HexaAgent dialogs render custom canvases with no native password/form fields.
    // Disabling AppKit's heuristic AutoFill controller prevents macOS from spawning
    // `com.apple.SafariPlatformSupport.Helper` ("AutoFill (HexaAgent)") on TaoView
    // focus and leaving it resident after dialog windows close.
    let key = NSString::from_str("NSAutoFillHeuristicControllerEnabled");
    // SAFETY: `+[NSNumber numberWithBool:]` returns a valid `NSNumber` object.
    let no: Retained<AnyObject> = unsafe { msg_send![class!(NSNumber), numberWithBool: false] };
    let dict = NSDictionary::from_slices(&[&*key], &[&*no]);
    // SAFETY: `dict` contains `NSString` keys and valid `NSNumber` plist values.
    unsafe {
        NSUserDefaults::standardUserDefaults().registerDefaults(&dict);
    }
}

#[cfg(target_os = "macos")]
pub(super) fn apply_macos_app_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::{NSBundle, NSData, NSString};

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    // Bundled .app uses CFBundleIconFile (AppIcon.icns) natively via IconServices.
    // Calling setApplicationIconImage() on a bundled app replaces it with a raw
    // custom Dock tile bitmap that bypasses macOS icon framing and renders oversized.
    if NSBundle::mainBundle()
        .pathForResource_ofType(
            Some(&NSString::from_str("AppIcon")),
            Some(&NSString::from_str("icns")),
        )
        .is_some()
    {
        return;
    }
    let padded = padded_macos_icon_png(APP_ICON_PNG);
    let data = NSData::with_bytes(padded.as_deref().unwrap_or(APP_ICON_PNG));
    if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
        // SAFETY: `image` is a valid non-null NSImage and we are on the main thread.
        unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image)) };
    }
}

/// Shared software renderer for the LocalSend tray drop panel (macOS + Windows).
#[cfg(any(target_os = "macos", windows))]
pub(super) fn paint_tray_drop_panel(
    c: &mut Canvas,
    size: [u32; 2],
    corner_radius: u32,
    dark: bool,
    accent: u32,
    hovered: bool,
    count: usize,
) {
    let [width, height] = size;
    let pal = Palette::for_theme(if dark { Theme::Dark } else { Theme::Light });
    c.clear(pal.surface);
    c.card(
        [0, 0, width, height],
        corner_radius,
        pal.border,
        pal.surface,
    );

    let pad = 12u32;
    let zx = pad;
    let zy = pad;
    let zw = width.saturating_sub(pad * 2);
    let zh = height.saturating_sub(pad * 2);
    let zone_fill = mix_color(pal.surface, accent, if hovered { 0.14 } else { 0.06 });
    let zone_stroke = mix_color(pal.surface, accent, if hovered { 0.95 } else { 0.60 });
    c.rounded_rect(zx, zy, zw, zh, 10, zone_fill);

    let dash = 6u32;
    let gap = 4u32;
    let step = dash + gap;
    let stroke = 2u32;
    let mut x = zx + 8;
    while x < zx + zw.saturating_sub(8) {
        let seg = dash.min(zx + zw - 8 - x);
        c.rect(x, zy, seg, stroke, zone_stroke);
        c.rect(x, zy + zh - stroke, seg, stroke, zone_stroke);
        x += step;
    }
    let mut y = zy + 8;
    while y < zy + zh.saturating_sub(8) {
        let seg = dash.min(zy + zh - 8 - y);
        c.rect(zx, y, stroke, seg, zone_stroke);
        c.rect(zx + zw - stroke, y, stroke, seg, zone_stroke);
        y += step;
    }

    let icon_color = mix_color(pal.surface, accent, if hovered { 1.0 } else { 0.85 });
    let cx = width / 2;
    let top = 34u32;
    c.rect(cx - 1, top, 2, 20, icon_color);
    for i in 0..7u32 {
        c.rect(cx - 7 + i, top + 13 + i, 2, 2, icon_color);
        c.rect(cx + 6 - i, top + 13 + i, 2, 2, icon_color);
    }
    c.rect(cx - 15, top + 22, 2, 8, icon_color);
    c.rect(cx + 13, top + 22, 2, 8, icon_color);
    c.rect(cx - 15, top + 28, 30, 2, icon_color);

    let title = match count {
        0 | 1 => "Drop to send".to_owned(),
        n => format!("Drop {n} items to send"),
    };
    let title_w = measure_text(&title, 14.0, true);
    c.text_sized(
        width.saturating_sub(title_w) / 2,
        84,
        &title,
        14.0,
        true,
        pal.ink,
    );

    let sub = "LocalSend · choose device next";
    let sub_w = measure_text(sub, 11.5, false);
    c.text_sized(
        width.saturating_sub(sub_w) / 2,
        108,
        sub,
        11.5,
        false,
        pal.muted,
    );
}

pub(super) fn dialog_window(
    title: impl Into<String>,
    width: u32,
    height: u32,
    theme_mode: ThemeMode,
) -> tao::window::WindowBuilder {
    let builder = tao::window::WindowBuilder::new()
        .with_title(title)
        .with_inner_size(tao::dpi::LogicalSize::new(width, height))
        .with_resizable(false)
        .with_theme(theme_mode.window_override())
        .with_visible(cfg!(target_os = "linux"));
    #[cfg(windows)]
    let builder = {
        use tao::{
            platform::windows::{IconExtWindows, WindowBuilderExtWindows},
            window::Icon,
        };
        let icon = Icon::from_resource(1, None).ok().or_else(embedded_app_icon);
        builder
            .with_window_icon(icon.clone())
            .with_taskbar_icon(icon)
    };
    #[cfg(target_os = "linux")]
    let builder = builder.with_window_icon(embedded_app_icon());
    builder
}

pub(super) fn focus_window(window: &tao::window::Window) {
    if window.is_minimized() {
        window.set_minimized(false);
    }
    window.set_visible(true);
    window.set_focus();
    window.request_redraw();
}

pub(super) fn configure_window(window: &tao::window::Window, title: &str, width: u32, height: u32) {
    window.set_title(title);
    window.set_inner_size(tao::dpi::LogicalSize::new(width, height));
    window.set_cursor_icon(tao::window::CursorIcon::Default);
    window.request_redraw();
}

pub(super) fn center_window(window: &tao::window::Window) {
    // tao = "=0.34.4" leaks +1 retain on every macOS NSWindow (alloc+init then
    // Retained::retain + setReleasedWhenClosed(false)). Because tao's
    // windowShouldClose: always returns NO, -[NSWindow close] only runs once
    // from UnownedWindow::drop; enabling releasedWhenClosed balances that +1.
    #[cfg(target_os = "macos")]
    {
        use objc2::{msg_send, runtime::AnyObject};
        use tao::platform::macos::WindowExtMacOS;
        let ns_window = window.ns_window().cast::<AnyObject>();
        if !ns_window.is_null() {
            // SAFETY: `ns_window` is a valid NSWindow on the main thread.
            unsafe {
                let _: () = msg_send![ns_window, setReleasedWhenClosed: true];
            }
        }
    }
    let Some(monitor) = window
        .current_monitor()
        .or_else(|| window.primary_monitor())
    else {
        return;
    };
    let mon_pos = monitor.position();
    let mon_size = monitor.size();
    let win_size = window.outer_size();
    let x = mon_pos.x + (mon_size.width as i32 - win_size.width as i32) / 2;
    let y = mon_pos.y + (mon_size.height as i32 - win_size.height as i32) / 2;
    window.set_outer_position(tao::dpi::PhysicalPosition::new(x, y));
}

#[cfg(test)]
pub(super) fn write_snapshot_png(
    canvas: &Canvas,
    expected_size: (u32, u32),
    snap_dir: Option<&std::path::Path>,
    name: &str,
) {
    let (pw, ph, rgba) = canvas.to_rgba();
    assert_eq!((pw, ph), expected_size);
    if let Some(dir) = snap_dir {
        let _ = std::fs::create_dir_all(dir);
        let file = std::fs::File::create(dir.join(format!("{name}.png"))).unwrap();
        let mut encoder = png::Encoder::new(file, pw, ph);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&rgba).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_edit_deletes_at_the_caret_until_select_all() {
        let mut value = String::from("aébcd");
        let mut editor = TextEdit::at_end(&value);
        assert_eq!(editor.visible(&value, 5, true), ("****".into(), 4));
        assert!(editor.edit(&mut value, KeyCode::Backspace));
        assert_eq!(value, "aébc");
        editor.edit(&mut value, KeyCode::Home);
        editor.place(value.chars().count(), 2, 5);
        assert!(editor.edit(&mut value, KeyCode::Backspace));
        assert_eq!(value, "abc");
        assert!(editor.edit(&mut value, KeyCode::Delete));
        assert_eq!(value, "ac");
        assert!(editor.insert(&mut value, "é", 10).unwrap());
        assert_eq!(value, "aéc");
        editor.selected = true;
        assert!(editor.edit(&mut value, KeyCode::Backspace));
        assert!(value.is_empty());
    }

    #[test]
    fn redraw_reuses_pixels_and_scales_rows_and_columns() {
        let mut canvas = Canvas::new(2, 2, 0);
        canvas.rect(1, 0, 1, 1, 7);
        let mut normal = [0; 4];
        canvas.copy_scaled_to(&mut normal, 2, 2);
        assert_eq!(normal, [0, 7, 0, 0]);
        let mut high_dpi = [0; 16];
        canvas.copy_scaled_to(&mut high_dpi, 4, 4);
        assert_eq!(high_dpi, [0, 0, 7, 7, 0, 0, 7, 7, 0, 0, 0, 0, 0, 0, 0, 0]);
        canvas.clear(1);
        canvas.copy_scaled_to(&mut normal, 2, 2);
        assert_eq!(normal, [1; 4]);
    }

    #[test]
    fn word_boundaries_and_theme_palette_work() {
        assert_eq!(prev_word_boundary("http://ha.local:8123", 20), 16);
        assert_eq!(prev_word_boundary("http://ha.local:8123", 16), 10);
        assert_eq!(next_word_boundary("hello world", 0), 6);
        assert_eq!(next_word_boundary("hello world", 6), 11);
        assert!(!Palette::for_theme(Theme::Light).dark);
        assert!(Palette::for_theme(Theme::Dark).dark);
        assert_eq!(ThemeMode::System.resolve(Theme::Dark), Theme::Dark);
        assert_eq!(ThemeMode::Light.resolve(Theme::Dark), Theme::Light);
        assert_eq!(ThemeMode::Dark.resolve(Theme::Light), Theme::Dark);
        let light_sw = native_switch_colors(Palette::LIGHT);
        let dark_sw = native_switch_colors(Palette::DARK);
        assert_ne!(light_sw.on, light_sw.off_fill);
        assert_ne!(dark_sw.on, dark_sw.off_fill);
    }

    #[test]
    fn caret_blinks_only_while_editing() {
        let mut caret = CaretBlink::default();
        let now = Instant::now();
        let deadline = now + Duration::from_millis(500);
        assert_eq!(caret.advance(false, now), (None, false));
        assert_eq!(caret.advance(true, now), (Some(deadline), true));
        assert!(caret.visible());
        assert_eq!(
            caret.advance(true, deadline),
            (Some(deadline + Duration::from_millis(500)), true)
        );
        assert!(!caret.visible());
        assert_eq!(caret.advance(false, deadline), (None, false));
    }
}
