//! Home Assistant door-sensor state machine and privacy-lock policy.
use super::Message;
use crate::{
    home_assistant::{DoorState, DoorWatch, FocusTarget, HaStatus, Settings as HaSettings},
    privacy::Privacy,
};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

pub(crate) enum DoorFocus {
    Open { target: FocusTarget, restore: bool },
    Closed,
    Reset,
}

pub(super) struct Door {
    pub(super) generation: u64,
    watch: Option<DoorWatch>,
    pub(super) state: DoorState,
    pub(super) ha: HaStatus,
    pub(super) release_at: Option<Instant>,
    pub(super) mic_released: bool,
    request: u64,
    pub(super) pending_enable: Option<u64>,
}

impl Door {
    pub(super) fn new() -> Self {
        Self {
            generation: 0,
            watch: None,
            state: DoorState::Unknown,
            ha: HaStatus::NotConfigured,
            release_at: None,
            mic_released: false,
            request: 0,
            pending_enable: None,
        }
    }

    pub(super) fn restart(
        &mut self,
        settings: &HaSettings,
        watch: bool,
        suspended: bool,
        tx: &mpsc::Sender<Message>,
    ) {
        self.watch = None;
        self.revoke_override();
        self.generation = self.generation.wrapping_add(1);
        self.observe(DoorState::Unknown, Instant::now());
        if settings.configured() {
            self.ha = HaStatus::Connecting;
            if !suspended {
                let tx = tx.clone();
                let generation = self.generation;
                self.watch = Some(DoorWatch::start(
                    settings.clone(),
                    watch && settings.door.is_some(),
                    move |state, status| {
                        let _ = tx.send(Message::Door(generation, state, status));
                    },
                ));
            }
        } else {
            self.ha = HaStatus::NotConfigured;
        }
    }

    pub(super) fn revoke_override(&mut self) {
        self.mic_released = false;
        self.pending_enable = None;
    }

    pub(super) fn observe(&mut self, state: DoorState, now: Instant) -> bool {
        let previous = self.state;
        let opened = previous == DoorState::Closed && state == DoorState::Open;
        if previous != state {
            self.state = state;
            let was_released = std::mem::take(&mut self.mic_released);
            self.pending_enable = None;
            self.release_at =
                (state == DoorState::Closed && !was_released && previous == DoorState::Open)
                    .then(|| now + Duration::from_secs(3));
        }
        opened
    }

    pub(super) fn allows_restore(&self) -> bool {
        self.state == DoorState::Closed && self.release_at.is_none()
    }

    pub(super) fn apply_privacy(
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
            // Keep the current mic state until the door state is known:
            // never lock or auto-mute, allow manual control, and preserve any
            // prior Open snapshot so confirmed Closed still restores it.
            privacy.set_lock(false);
            return Protection::Unconfirmed;
        }
        if self.mic_released {
            // Restore the snapshot without turning it into a manual mute.
            privacy.set_lock(false);
            return Protection::Manual;
        }
        let locked =
            self.state == DoorState::Open || (self.release_at.is_some() && privacy.locked());
        privacy.set_lock(locked);
        if locked {
            Protection::Locked
        } else {
            Protection::Released
        }
    }

    pub(super) fn reachable_state(&self, suspended: bool) -> bool {
        !suspended && !matches!(self.state, DoorState::Unknown | DoorState::Offline)
    }

    pub(super) fn request_enable(&mut self, settings: &HaSettings, tx: &mpsc::Sender<Message>) {
        if self.pending_enable.is_some() {
            return;
        }
        self.request = self.request.wrapping_add(1);
        self.pending_enable = Some(self.request);
        let (generation, request) = (self.generation, self.request);
        let settings = settings.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let state = crate::home_assistant::probe_door(&settings).unwrap_or(DoorState::Unknown);
            let _ = tx.send(Message::DoorAuthorized(generation, request, state));
        });
    }

    pub(super) fn finish_enable(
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
pub(super) enum Protection {
    Manual,
    Unconfirmed,
    Locked,
    Released,
}

impl Protection {
    pub(super) fn allows_restore(self) -> bool {
        matches!(self, Self::Manual | Self::Released)
    }

    pub(super) fn allows_manual_control(self) -> bool {
        matches!(self, Self::Manual | Self::Unconfirmed)
    }
}
