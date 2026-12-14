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
        self.generation = self.generation.wrapping_add(1);
        self.observe(DoorState::Unknown, Instant::now());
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

    pub fn observe(&mut self, state: DoorState, now: Instant) -> bool {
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
        let locked =
            self.state == DoorState::Open || (self.release_at.is_some() && privacy.locked());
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
