use super::Message;
use crate::{
    audio::{Audio, Notify, Watch, WatchEvent},
    logging::RetryLog,
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const CHANGED: u8 = 1;
const TOPOLOGY: u8 = 2;
const FAILED: u8 = 4;
const PLAYBACK: u8 = 8;

enum Subscription {
    Starting(Instant),
    Ready,
    Retry(Instant),
}

pub(super) struct AudioEvents {
    watch: Option<Watch>,
    generation: u64,
    pending: Arc<AtomicU8>,
    state: Subscription,
    power_ready: bool,
    retry_delay: Duration,
    errors: RetryLog,
}

impl AudioEvents {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            watch: None,
            generation: 0,
            pending: Arc::default(),
            state: Subscription::Retry(now),
            power_ready: false,
            retry_delay: Duration::from_secs(1),
            errors: RetryLog::default(),
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.state {
            Subscription::Starting(deadline) | Subscription::Retry(deadline) => Some(deadline),
            Subscription::Ready => None,
        }
    }

    pub(super) fn maintain(
        &mut self,
        audio: &Audio,
        tx: &mpsc::Sender<Message>,
        path: &Path,
        now: Instant,
    ) {
        match self.state {
            Subscription::Retry(at) if now >= at => {
                match audio.watch(notifier(self.generation, self.pending.clone(), tx.clone())) {
                    Ok(watch) => {
                        self.watch = Some(watch);
                        self.state =
                            Subscription::Starting(Instant::now() + Duration::from_secs(5));
                    }
                    Err(error) => self.failed(path, now, format_args!("{error:#}")),
                }
            }
            Subscription::Starting(at) if now >= at => {
                self.failed(path, now, format_args!("subscription did not become ready"));
            }
            _ => {}
        }
    }

    pub(super) fn accepts(&self, generation: u64) -> bool {
        self.generation == generation && self.watch.is_some()
    }

    pub(super) fn take_changes(&self, generation: u64) -> Option<WatchEvent> {
        if !self.accepts(generation) {
            return None;
        }
        // Clear before reading audio. A change during the read must schedule another pass.
        let changes = self.pending.fetch_and(PLAYBACK, Ordering::AcqRel) & !PLAYBACK;
        match changes {
            0 => None,
            changes if changes & FAILED != 0 => Some(WatchEvent::Failed),
            changes if changes & TOPOLOGY != 0 => Some(WatchEvent::Topology),
            _ => Some(WatchEvent::Changed),
        }
    }

    pub(super) fn take_playback(&self, generation: u64) -> bool {
        self.accepts(generation)
            && self.pending.fetch_and(!PLAYBACK, Ordering::AcqRel) & PLAYBACK != 0
    }

    pub(super) fn ready(&mut self) {
        self.state = Subscription::Ready;
        self.retry_delay = Duration::from_secs(1);
        self.errors.recovered();
    }

    pub(super) fn set_power_ready(&mut self, ready: bool) {
        self.power_ready = ready;
    }

    pub(super) fn refresh(&mut self, audio: &Audio, path: &Path, now: Instant) -> bool {
        if let Some(watch) = &mut self.watch
            && let Err(error) = watch.refresh(audio)
        {
            self.failed(path, now, format_args!("{error:#}"));
            return false;
        }
        true
    }

    pub(super) fn failed(&mut self, path: &Path, now: Instant, error: std::fmt::Arguments<'_>) {
        self.errors.failure(
            path,
            format_args!("Audio change notifications unavailable: {error}"),
        );
        self.generation = self.generation.wrapping_add(1);
        self.pending = Arc::default();
        self.power_ready = false;
        self.state = Subscription::Retry(now + self.retry_delay);
        self.retry_delay = (self.retry_delay * 2).min(Duration::from_secs(30));
        self.watch.take();
    }

    pub(super) fn backstop_interval(&self, protected: bool, locked: bool) -> Option<Duration> {
        // Keep the locked Windows interval pending native device and wake qualification.
        let needs_backstop = !matches!(self.state, Subscription::Ready)
            || (protected && !self.power_ready)
            || (cfg!(windows) && locked);
        needs_backstop.then_some(Duration::from_millis(if locked { 250 } else { 750 }))
    }
}

fn notifier(generation: u64, pending: Arc<AtomicU8>, tx: mpsc::Sender<Message>) -> Notify {
    Arc::new(move |event| {
        let message = match event {
            WatchEvent::Changed | WatchEvent::Topology | WatchEvent::Failed => {
                let bit = match event {
                    WatchEvent::Topology => TOPOLOGY,
                    WatchEvent::Failed => FAILED,
                    _ => CHANGED,
                };
                if pending.fetch_or(bit, Ordering::AcqRel) & !PLAYBACK != 0 {
                    return;
                }
                Message::AudioChanged(generation)
            }
            WatchEvent::Playback => {
                if pending.fetch_or(PLAYBACK, Ordering::AcqRel) & PLAYBACK != 0 {
                    return;
                }
                Message::PlaybackChanged(generation)
            }
            _ => Message::AudioWatch(generation, event),
        };
        let _ = tx.send(message);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_bursts_leave_one_wake_and_keep_topology_changes() {
        let (tx, rx) = mpsc::channel();
        let pending = Arc::new(AtomicU8::new(0));
        let notify = notifier(3, pending.clone(), tx);
        for _ in 0..128 {
            notify(WatchEvent::Changed);
        }
        notify(WatchEvent::Topology);
        assert!(matches!(rx.try_recv(), Ok(Message::AudioChanged(3))));
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(pending.swap(0, Ordering::AcqRel), CHANGED | TOPOLOGY);

        notify(WatchEvent::Changed);
        assert!(matches!(rx.try_recv(), Ok(Message::AudioChanged(3))));
        assert_eq!(pending.swap(0, Ordering::AcqRel), CHANGED);

        for _ in 0..128 {
            notify(WatchEvent::Failed);
        }
        assert!(matches!(rx.try_recv(), Ok(Message::AudioChanged(3))));
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(pending.swap(0, Ordering::AcqRel), FAILED);
    }

    #[test]
    fn idle_backstop_depends_on_observer_coverage() {
        let mut events = AudioEvents::new(Instant::now());
        assert_eq!(
            events.backstop_interval(false, false),
            Some(Duration::from_millis(750))
        );
        events.ready();
        assert_eq!(events.backstop_interval(false, false), None);
        assert_eq!(
            events.backstop_interval(true, true),
            Some(Duration::from_millis(250))
        );
        events.set_power_ready(true);
        assert_eq!(events.backstop_interval(true, false), None);
        assert_eq!(
            events.backstop_interval(true, true),
            cfg!(windows).then_some(Duration::from_millis(250))
        );
    }
}
