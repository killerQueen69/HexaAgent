//! Lock-free bounded concurrency permit for background worker threads.
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) struct WorkerPermit(&'static AtomicUsize);

impl WorkerPermit {
    pub(crate) fn try_acquire(counter: &'static AtomicUsize, limit: usize) -> Option<Self> {
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < limit).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(counter))
    }
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_limit_and_releases_on_drop() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let p1 = WorkerPermit::try_acquire(&COUNTER, 2);
        let p2 = WorkerPermit::try_acquire(&COUNTER, 2);
        assert!(p1.is_some());
        assert!(p2.is_some());
        assert!(WorkerPermit::try_acquire(&COUNTER, 2).is_none());
        drop(p1);
        assert!(WorkerPermit::try_acquire(&COUNTER, 2).is_some());
        drop(p2);
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);
    }
}
