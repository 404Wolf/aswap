//! Time as values: the caller reads the clocks, this crate never does.
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// A monotonic instant in milliseconds since an arbitrary, process-local
/// origin (the caller maps its own clock onto it). For deadlines and
/// spacing; never persisted or sent between processes.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct MonoTime(pub u64);
impl MonoTime {
    pub fn from_millis(ms: u64) -> Self {
        Self(ms)
    }
    pub fn as_millis(self) -> u64 {
        self.0
    }
    /// This instant plus `d`, saturating.
    pub fn after(self, d: Duration) -> Self {
        Self(
            self.0
                .saturating_add(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        )
    }
    /// The time from `earlier` to this instant; zero if `earlier` is later.
    pub fn since(self, earlier: Self) -> Duration {
        Duration::from_millis(self.0.saturating_sub(earlier.0))
    }
    /// The time left until `deadline`; zero once it has passed.
    pub fn until(self, deadline: Self) -> Duration {
        deadline.since(self)
    }
}

/// Seconds in a day.
pub const DAY: u64 = 86_400;

/// The UTC day number (days since 1970-01-01) of Unix time `at`.
pub fn utc_day(at: u64) -> u64 {
    at / DAY
}

/// A short human duration: `45s`, `12m`, `3h05m`, `2d4h`.
pub fn duration_text(seconds: u64) -> String {
    let minutes = seconds.div_ceil(60);
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{minutes}m"),
        3600..86_400 => format!("{}h{:02}m", minutes / 60, minutes % 60),
        _ => format!("{}d{}h", minutes / 1440, minutes % 1440 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_time_saturates() {
        let t = MonoTime::from_millis(1_000);
        assert_eq!(t.after(Duration::from_secs(2)), MonoTime(3_000));
        assert_eq!(MonoTime(u64::MAX).after(Duration::from_secs(1)).0, u64::MAX);
        assert_eq!(t.since(MonoTime(4_000)), Duration::ZERO);
        assert_eq!(t.until(MonoTime(1_500)), Duration::from_millis(500));
    }

    #[test]
    fn days_and_durations() {
        // 2031-03-10T12:00:00Z and the next UTC midnight.
        assert_eq!(utc_day(1_930_910_400), 22_348);
        assert_eq!(utc_day(1_930_953_600), 22_349);
        assert_eq!(duration_text(45), "45s");
        assert_eq!(duration_text(61), "2m");
        assert_eq!(duration_text(3_900), "1h05m");
        assert_eq!(duration_text(6 * DAY), "6d0h");
    }
}
