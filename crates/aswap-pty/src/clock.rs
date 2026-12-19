//! `CLOCK_MONOTONIC` as [`MonoTime`]: system-wide, so deadlines survive an
//! exec handoff (spec §10).
use aswap_core::MonoTime;
use std::time::Duration;

/// Now on `CLOCK_MONOTONIC`, in milliseconds.
pub fn now() -> MonoTime {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes the timespec it is given.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    assert_eq!(rc, 0, "CLOCK_MONOTONIC is always available");
    let ms = u64::try_from(ts.tv_sec).unwrap_or(0) * 1000
        + u64::try_from(ts.tv_nsec).unwrap_or(0) / 1_000_000;
    MonoTime::from_millis(ms)
}

/// The deadline `d` from now.
pub fn after(d: Duration) -> MonoTime {
    now().after(d)
}

/// Milliseconds until `deadline` for `poll(2)`: 0 once passed, capped.
pub(crate) fn poll_timeout(deadline: MonoTime) -> libc::c_int {
    let left = now().until(deadline).as_millis();
    libc::c_int::try_from(left).unwrap_or(libc::c_int::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_moves_forward() {
        let a = now();
        let b = now();
        assert!(b >= a);
        assert!(after(Duration::from_secs(5)) > a);
        assert_eq!(poll_timeout(MonoTime::from_millis(0)), 0);
    }
}
