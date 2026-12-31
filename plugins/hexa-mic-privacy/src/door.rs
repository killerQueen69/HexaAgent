//! Home Assistant door-sensor state machine and privacy-lock policy.
use crate::{
    ha::{DoorState, DoorWatch, HaCredentials, HaStatus},
    privacy::Privacy,
};
use std::time::{Duration, Instant};

pub struct Door {
    pub generation: u64,
    watch: Option<DoorWatch>,
    pub state: DoorState,
    pub ha: HaStatus,
    pub release_at: Option<Instant>,
    pub mic_released: bool,
    was_open: bool,
    request: u64,
    pub pending_enable: Option<u64>,
}

impl Door {
    pub fn new() -> Self {
        Self {
            generation: 0,
            watch: None,
            state: DoorState::Unknown,
            ha: HaStatus::NotConfigured,
            release_at: None,
            mic_released: false,
            was_open: false,
            request: 0,
            pending_enable: None,
        }
    }

    pub fn restart<F>(
        &mut self,
        creds: &HaCredentials,
        door_entity: Option<&str>,
        protected: bool,
        suspended: bool,
        on_update: F,
    ) where
        F: Fn(u64, DoorState, HaStatus) + Send + 'static,
    {
        self.watch = None;
        self.revoke_override();
        self.was_open = false;
        self.generation = self.generation.wrapping_add(1);
        self.observe(DoorState::Unknown, Instant::now(), Duration::ZERO);
        if !creds.configured() {
            self.ha = HaStatus::NotConfigured;
            return;
        }
        let Some(entity) = door_entity.filter(|s| !s.trim().is_empty()) else {
            self.ha = HaStatus::Connected;
            return;
        };
        if !protected {
            self.ha = HaStatus::Connected;
            return;
        }
        self.ha = HaStatus::Connecting;
        if !suspended {
            let generation = self.generation;
            self.watch = Some(DoorWatch::start(
                creds.clone(),
                entity.to_owned(),
                move |state, status| {
                    on_update(generation, state, status);
                },
            ));
        }
    }

    pub fn revoke_override(&mut self) {
        self.mic_released = false;
        self.pending_enable = None;
    }

    pub fn cancel_release_delay(&mut self) -> bool {
        let had_delay = self.release_at.take().is_some();
        self.was_open = false;
        had_delay
    }

    pub fn poll_release(&mut self, now: Instant) -> bool {
        if self.release_at.is_some_and(|at| now >= at) {
            self.release_at = None;
            self.was_open = false;
            true
        } else {
            false
        }
    }

    pub fn observe(
        &mut self,
        state: DoorState,
        now: Instant,
        release_delay: Duration,
    ) -> DoorTransition {
        let previous = self.state;
        if previous == state {
            return DoorTransition::None;
        }
        self.state = state;
        let was_released = std::mem::take(&mut self.mic_released);
        self.pending_enable = None;
        match state {
            DoorState::Open => {
                // Only emit Opened when entering a fresh privacy cycle from steady-state Closed;
                // reopening during the close cooldown keeps the lock active without re-triggering.
                let entered =
                    previous == DoorState::Closed && !self.was_open && self.release_at.is_none();
                self.was_open = true;
                self.release_at = None;
                if entered {
                    DoorTransition::Opened
                } else {
                    DoorTransition::None
                }
            }
            DoorState::Closed => {
                if self.was_open && !was_released && !release_delay.is_zero() {
                    self.release_at = Some(now + release_delay);
                    DoorTransition::None
                } else {
                    let had_open = std::mem::take(&mut self.was_open);
                    self.release_at = None;
                    if had_open {
                        DoorTransition::Released
                    } else {
                        DoorTransition::None
                    }
                }
            }
            DoorState::Offline | DoorState::Unknown => {
                self.release_at = None;
                DoorTransition::None
            }
        }
    }

    pub fn allows_restore(&self) -> bool {
        self.state == DoorState::Closed && self.release_at.is_none()
    }

    pub fn apply_privacy(
        &self,
        privacy: &mut Privacy,
        protected: bool,
        suspended: bool,
    ) -> Protection {
        if !protected {
            privacy.enter_manual_mode();
            return Protection::Manual;
        }
        if suspended || matches!(self.state, DoorState::Offline | DoorState::Unknown) {
            privacy.set_lock(false);
            return Protection::Unconfirmed;
        }
        if self.mic_released {
            privacy.set_lock(false);
            return Protection::Manual;
        }
        let locked = self.state == DoorState::Open || self.release_at.is_some();
        privacy.set_lock(locked);
        if locked {
            Protection::Locked
        } else {
            Protection::Released
        }
    }

    pub fn request_enable<F>(&mut self, creds: &HaCredentials, door_entity: &str, on_done: F)
    where
        F: FnOnce(u64, u64, DoorState) + Send + 'static,
    {
        if self.pending_enable.is_some() {
            return;
        }
        self.request = self.request.wrapping_add(1);
        self.pending_enable = Some(self.request);
        let (generation, request) = (self.generation, self.request);
        let creds = creds.clone();
        let entity = door_entity.to_owned();
        std::thread::spawn(move || {
            let state = crate::ha::probe_door(&creds, &entity).unwrap_or(DoorState::Unknown);
            on_done(generation, request, state);
        });
    }

    pub fn finish_enable(
        &mut self,
        generation: u64,
        request: u64,
        state: DoorState,
        allow_override: bool,
    ) -> Option<bool> {
        if generation != self.generation || self.pending_enable != Some(request) {
            return None;
        }
        self.pending_enable = None;
        if matches!(state, DoorState::Unknown | DoorState::Offline) {
            self.ha = HaStatus::Offline;
            self.was_open = false;
            self.observe(DoorState::Offline, Instant::now(), Duration::ZERO);
            return Some(true);
        }
        if self.state != state {
            return Some(false);
        }
        if allow_override && state == DoorState::Open {
            self.mic_released = true;
            return Some(true);
        }
        Some(self.allows_restore())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoorTransition {
    None,
    Opened,
    Released,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    Manual,
    Unconfirmed,
    Locked,
    Released,
}

impl Protection {
    pub fn allows_restore(self) -> bool {
        matches!(self, Self::Manual | Self::Released)
    }

    pub fn allows_manual_control(self) -> bool {
        matches!(self, Self::Manual | Self::Unconfirmed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_enable_allows_unmute_when_ha_probe_fails_offline() {
        let mut door = Door::new();
        door.state = DoorState::Open;
        door.ha = HaStatus::Connected;
        door.generation = 1;
        door.pending_enable = Some(7);

        let allowed = door.finish_enable(1, 7, DoorState::Unknown, true);
        assert_eq!(allowed, Some(true));
        assert_eq!(door.state, DoorState::Offline);
        assert_eq!(door.ha, HaStatus::Offline);
    }

    #[test]
    fn repeated_open_close_suppresses_triggers_during_cooldown_and_zero_restores_immediately() {
        let mut door = Door::new();
        let t0 = Instant::now();
        let delay = Duration::from_secs(3);

        assert_eq!(
            door.observe(DoorState::Closed, t0, delay),
            DoorTransition::None
        );
        assert!(door.allows_restore());

        // First open enters the privacy cycle.
        assert_eq!(
            door.observe(DoorState::Open, t0 + Duration::from_secs(1), delay),
            DoorTransition::Opened
        );
        assert!(door.release_at.is_none());

        // Closing starts the 3s cooldown without releasing or triggering yet.
        assert_eq!(
            door.observe(DoorState::Closed, t0 + Duration::from_secs(2), delay),
            DoorTransition::None
        );
        assert_eq!(door.release_at, Some(t0 + Duration::from_secs(5)));
        assert!(!door.allows_restore());

        // Duplicate Closed during cooldown does nothing.
        assert_eq!(
            door.observe(
                DoorState::Closed,
                t0 + Duration::from_secs(2) + Duration::from_millis(200),
                delay
            ),
            DoorTransition::None
        );
        assert_eq!(door.release_at, Some(t0 + Duration::from_secs(5)));

        // Re-opening during cooldown cancels the previous timer without re-triggering Opened.
        assert_eq!(
            door.observe(DoorState::Open, t0 + Duration::from_secs(3), delay),
            DoorTransition::None
        );
        assert!(door.release_at.is_none());

        // Closing again starts a fresh 3s cooldown without releasing yet.
        assert_eq!(
            door.observe(DoorState::Closed, t0 + Duration::from_secs(4), delay),
            DoorTransition::None
        );
        assert_eq!(door.release_at, Some(t0 + Duration::from_secs(7)));
        assert!(!door.poll_release(t0 + Duration::from_secs(6)));
        assert!(!door.allows_restore());

        // Once the full 3s elapses, poll_release releases cleanly.
        assert!(door.poll_release(t0 + Duration::from_secs(7)));
        assert!(door.allows_restore());
        assert!(!door.poll_release(t0 + Duration::from_secs(8)));

        // After full release, a new open starts a fresh cycle.
        assert_eq!(
            door.observe(
                DoorState::Open,
                t0 + Duration::from_secs(10),
                Duration::ZERO
            ),
            DoorTransition::Opened
        );
        // Zero-second delay releases immediately without scheduling release_at.
        assert_eq!(
            door.observe(
                DoorState::Closed,
                t0 + Duration::from_secs(11),
                Duration::ZERO,
            ),
            DoorTransition::Released
        );
        assert!(door.release_at.is_none());
        assert!(door.allows_restore());
    }

    #[test]
    fn offline_flicker_while_open_or_cooling_down_still_applies_release_delay_on_close() {
        let mut door = Door::new();
        let t0 = Instant::now();
        let delay = Duration::from_secs(3);

        door.observe(DoorState::Open, t0, delay);
        door.observe(DoorState::Offline, t0 + Duration::from_secs(1), delay);
        assert!(door.release_at.is_none());

        assert_eq!(
            door.observe(DoorState::Closed, t0 + Duration::from_secs(2), delay),
            DoorTransition::None
        );
        assert_eq!(door.release_at, Some(t0 + Duration::from_secs(5)));

        // Offline flicker during cooldown must not bypass the release delay on reconnect.
        door.observe(DoorState::Offline, t0 + Duration::from_secs(3), delay);
        assert!(door.release_at.is_none());
        assert_eq!(
            door.observe(DoorState::Closed, t0 + Duration::from_secs(4), delay),
            DoorTransition::None
        );
        assert_eq!(door.release_at, Some(t0 + Duration::from_secs(7)));

        assert!(door.cancel_release_delay());
        assert!(door.allows_restore());
    }
}
