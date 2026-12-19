//! Monotonic time for timeouts and backoff, injectable for tests.
use aswap_core::MonoTime;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A source of monotonic time.
pub trait Clock {
    fn now(&self) -> MonoTime;
}

/// `CLOCK_MONOTONIC` (system-wide, so instants survive an exec).
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> MonoTime {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid, writable timespec.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        assert_eq!(rc, 0, "CLOCK_MONOTONIC is always available");
        let ms = (ts.tv_sec as u64)
            .saturating_mul(1000)
            .saturating_add(ts.tv_nsec as u64 / 1_000_000);
        MonoTime::from_millis(ms)
    }
}

/// A clock that moves only when told to; clones share the time.
#[derive(Clone, Debug, Default)]
pub struct ManualClock(Arc<AtomicU64>);
impl ManualClock {
    pub fn new(at: MonoTime) -> Self {
        Self(Arc::new(AtomicU64::new(at.as_millis())))
    }
    pub fn advance(&self, d: std::time::Duration) {
        let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
    pub fn set(&self, at: MonoTime) {
        self.0.store(at.as_millis(), Ordering::SeqCst);
    }
}
impl Clock for ManualClock {
    fn now(&self) -> MonoTime {
        MonoTime::from_millis(self.0.load(Ordering::SeqCst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn clocks_move_forward() {
        let a = SystemClock.now();
        assert!(SystemClock.now() >= a);
        let m = ManualClock::new(MonoTime::from_millis(5));
        let shared = m.clone();
        m.advance(Duration::from_secs(2));
        assert_eq!(shared.now(), MonoTime::from_millis(2_005));
    }
}
