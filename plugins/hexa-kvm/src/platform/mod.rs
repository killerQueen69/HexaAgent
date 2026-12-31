//! Cross-platform OS input capture (Host) and emulation (Client) + screen-edge geometry.
use crate::{
    config::{ReturnEdge, ScreenEdge},
    keymap::HotkeyChord,
    wire::InputEvent,
};
use anyhow::Result;
use std::sync::mpsc;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as imp;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as imp;

pub const ENTRY_COOLDOWN_MS: u64 = 180;
pub const EDGE_INSET_PX: i32 = 4;

/// Union bounding box of all active displays in OS screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenBounds {
    pub min_x: i32,
    pub min_y: i32,
    pub max_x: i32,
    pub max_y: i32,
}

impl ScreenBounds {
    pub fn width(self) -> i32 {
        (self.max_x - self.min_x).max(1)
    }

    pub fn height(self) -> i32 {
        (self.max_y - self.min_y).max(1)
    }

    pub fn center(self) -> (i32, i32) {
        (
            self.min_x + self.width() / 2,
            self.min_y + self.height() / 2,
        )
    }

    #[cfg(target_os = "macos")]
    pub fn clamp(self, x: i32, y: i32) -> (i32, i32) {
        (
            x.clamp(self.min_x, self.max_x - 1),
            y.clamp(self.min_y, self.max_y - 1),
        )
    }

    /// Detect if a cursor at `(x, y)` moving by `(dx, dy)` is pushing across a screen edge.
    pub fn detect_edge_cross(
        self,
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
        enabled_edges: [bool; 4],
    ) -> Option<(ScreenEdge, u16)> {
        if enabled_edges[ScreenEdge::Left.to_wire() as usize] && x <= self.min_x && dx < 0 {
            return Some((ScreenEdge::Left, self.norm_y(y)));
        }
        if enabled_edges[ScreenEdge::Right.to_wire() as usize] && x >= self.max_x - 1 && dx > 0 {
            return Some((ScreenEdge::Right, self.norm_y(y)));
        }
        if enabled_edges[ScreenEdge::Top.to_wire() as usize] && y <= self.min_y && dy < 0 {
            return Some((ScreenEdge::Top, self.norm_x(x)));
        }
        if enabled_edges[ScreenEdge::Bottom.to_wire() as usize] && y >= self.max_y - 1 && dy > 0 {
            return Some((ScreenEdge::Bottom, self.norm_x(x)));
        }
        None
    }

    /// Detect if a Client cursor at `(x, y)` receiving `(dx, dy)` crosses back past `return_edge`.
    pub fn detect_return_cross(
        self,
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
        return_edge: ScreenEdge,
    ) -> Option<u16> {
        let nx = x.saturating_add(dx);
        let ny = y.saturating_add(dy);
        match return_edge {
            ScreenEdge::Left if nx < self.min_x && dx < 0 => Some(self.norm_y(ny)),
            ScreenEdge::Right if nx >= self.max_x && dx > 0 => Some(self.norm_y(ny)),
            ScreenEdge::Top if ny < self.min_y && dy < 0 => Some(self.norm_x(nx)),
            ScreenEdge::Bottom if ny >= self.max_y && dy > 0 => Some(self.norm_x(nx)),
            _ => None,
        }
    }

    /// Compute the pixel position on `edge` (nudged `EDGE_INSET_PX` inward) for `pos_norm`.
    pub fn entry_point(self, edge: ScreenEdge, pos_norm: u16) -> (i32, i32) {
        let inset = EDGE_INSET_PX.min(self.width() / 4).min(self.height() / 4);
        match edge {
            ScreenEdge::Left => (self.min_x + inset, self.denorm_y(pos_norm)),
            ScreenEdge::Right => (self.max_x - 1 - inset, self.denorm_y(pos_norm)),
            ScreenEdge::Top => (self.denorm_x(pos_norm), self.min_y + inset),
            ScreenEdge::Bottom => (self.denorm_x(pos_norm), self.max_y - 1 - inset),
        }
    }

    pub fn norm_x(self, x: i32) -> u16 {
        let frac = ((x - self.min_x) as f64 / self.width() as f64).clamp(0.0, 1.0);
        (frac * f64::from(u16::MAX)).round() as u16
    }

    pub fn norm_y(self, y: i32) -> u16 {
        let frac = ((y - self.min_y) as f64 / self.height() as f64).clamp(0.0, 1.0);
        (frac * f64::from(u16::MAX)).round() as u16
    }

    pub fn denorm_x(self, norm: u16) -> i32 {
        let frac = f64::from(norm) / f64::from(u16::MAX);
        (self.min_x + (frac * f64::from(self.width() - 1)).round() as i32)
            .clamp(self.min_x, self.max_x - 1)
    }

    pub fn denorm_y(self, norm: u16) -> i32 {
        let frac = f64::from(norm) / f64::from(u16::MAX);
        (self.min_y + (frac * f64::from(self.height() - 1)).round() as i32)
            .clamp(self.min_y, self.max_y - 1)
    }
}

#[derive(Clone, Debug)]
pub enum CaptureEvent {
    EdgeCrossed { edge: ScreenEdge, pos_norm: u16 },
    Input(InputEvent),
    EmergencyRelease,
}

#[derive(Clone, Debug)]
pub enum CaptureCmd {
    /// Update which 4 edges have an active connected peer (`[Left, Right, Top, Bottom]`).
    SetEnabledEdges([bool; 4]),
    /// Update custom pause/release chord intercepted even while controlling a remote PC.
    SetPauseHotkey(Option<HotkeyChord>),
    /// Begin swallowing local input and streaming relative deltas/keys.
    EnterRemote,
    /// Stop swallowing local input and place cursor on `edge` at `pos_norm`.
    ExitRemote {
        edge: Option<ScreenEdge>,
        pos_norm: u16,
    },
    Stop,
}

pub struct PermissionStatus {
    pub ok: bool,
    pub message: String,
    pub settings_url: Option<&'static str>,
}

pub fn check_permissions() -> PermissionStatus {
    imp::check_permissions()
}

pub fn os_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(windows) {
        "Windows"
    } else {
        "Linux"
    }
}

pub struct HostCapture {
    inner: imp::HostCaptureImpl,
}

impl HostCapture {
    pub fn start(
        enabled_edges: [bool; 4],
        pause_hotkey: Option<HotkeyChord>,
        tx: mpsc::Sender<CaptureEvent>,
    ) -> Result<Self> {
        Ok(Self {
            inner: imp::HostCaptureImpl::start(enabled_edges, pause_hotkey, tx)?,
        })
    }

    pub fn send(&self, cmd: CaptureCmd) {
        self.inner.send(cmd);
    }
}

pub struct ClientEmulator {
    inner: imp::ClientEmulatorImpl,
    return_edge_pref: ReturnEdge,
    active_return_edge: ScreenEdge,
    entered_at: std::time::Instant,
    active: bool,
    swap_cmd_ctrl: bool,
}

impl ClientEmulator {
    pub fn new(return_edge_pref: ReturnEdge, swap_cmd_ctrl: bool) -> Result<Self> {
        Ok(Self {
            inner: imp::ClientEmulatorImpl::new()?,
            return_edge_pref,
            active_return_edge: ScreenEdge::Left,
            entered_at: std::time::Instant::now(),
            active: false,
            swap_cmd_ctrl,
        })
    }

    pub fn set_options(&mut self, return_edge_pref: ReturnEdge, swap_cmd_ctrl: bool) {
        self.return_edge_pref = return_edge_pref;
        self.swap_cmd_ctrl = swap_cmd_ctrl;
    }

    pub fn enter(&mut self, entry_edge: ScreenEdge, pos_norm: u16) {
        self.active = true;
        self.active_return_edge = self.return_edge_pref.resolve(entry_edge);
        self.entered_at = std::time::Instant::now();
        self.inner.enter(entry_edge, pos_norm);
    }

    /// Inject an input event. Returns `Some(pos_norm)` if the cursor crossed the return edge.
    pub fn apply(&mut self, event: InputEvent) -> Option<u16> {
        let can_return = self.active
            && self.entered_at.elapsed() >= std::time::Duration::from_millis(ENTRY_COOLDOWN_MS);
        let mapped = match event {
            InputEvent::Key { evdev, pressed } => InputEvent::Key {
                evdev: crate::keymap::maybe_swap_cmd_ctrl(evdev, self.swap_cmd_ctrl),
                pressed,
            },
            other => other,
        };
        let leave = self.inner.apply(
            mapped,
            if can_return {
                Some(self.active_return_edge)
            } else {
                None
            },
        );
        if leave.is_some() {
            self.release_all();
        }
        leave
    }

    pub fn release_all(&mut self) {
        self.active = false;
        self.inner.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_bounds_edge_and_return_geometry() {
        let b = ScreenBounds {
            min_x: 0,
            min_y: 0,
            max_x: 1920,
            max_y: 1080,
        };
        // Cross right edge at mid-height
        let crossed = b.detect_edge_cross(1919, 540, 3, 0, [false, true, false, false]);
        assert!(matches!(crossed, Some((ScreenEdge::Right, p)) if (32000..=33500).contains(&p)));

        // Disabled edge ignored
        assert!(
            b.detect_edge_cross(0, 540, -3, 0, [false, true, false, false])
                .is_none()
        );

        // Entry point nudges inward from left edge
        let (ex, ey) = b.entry_point(ScreenEdge::Left, 32768);
        assert_eq!(ex, EDGE_INSET_PX);
        assert!((535..=545).contains(&ey));

        // Return across left edge triggers Leave
        assert!(
            b.detect_return_cross(2, 540, -5, 0, ScreenEdge::Left)
                .is_some()
        );
        assert!(
            b.detect_return_cross(2, 540, 5, 0, ScreenEdge::Left)
                .is_none()
        );
    }
}
