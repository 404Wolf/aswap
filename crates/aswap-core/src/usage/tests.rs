use super::*;

const AT: u64 = 1_000_000;

fn window(name: &str, used: f64, reset: Option<u64>, minutes: u64) -> Window {
    Window {
        name: name.into(),
        used_percent: used,
        resets_at: reset,
        duration_minutes: Some(minutes),
    }
}
fn weekly(used: f64, reset: Option<u64>) -> Window {
    window("weekly", used, reset, WEEK_MINUTES)
}
fn reading(fetched_at: u64, windows: Vec<Window>) -> Cached {
    Cached {
        usage: Usage {
            windows,
            ..Default::default()
        },
        fetched_at,
        ..Default::default()
    }
}
fn usage(windows: Vec<Window>) -> Usage {
    Usage {
        windows,
        ..Default::default()
    }
}

#[test]
fn every_reason_and_only_fresh_is_usable() {
    let fresh = reading(AT - 10, vec![weekly(40.0, Some(AT + 60))]);
    let error = fresh.failed(ReadError::ScreenUnrecognized);
    let never = Cached::default();
    let stale = reading(AT - STALE_AFTER - 1, vec![weekly(40.0, None)]);
    let reset = reading(AT - 10, vec![weekly(100.0, Some(AT))]);
    let empty = reading(AT - 10, Vec::new());
    let old = reading(AT - 60, vec![weekly(100.0, Some(AT + 600))]);
    let unverified = old.observed(Usage::default(), AT - 10, 0);
    assert!(!unverified.unverified_limits.is_empty());
    let cases = [
        (fresh, Reason::Fresh, Some(10)),
        (error, Reason::Error, Some(10)),
        (never, Reason::NeverFetched, None),
        (stale, Reason::Stale, Some(STALE_AFTER + 1)),
        (reset, Reason::ResetPassed, Some(10)),
        (empty, Reason::NoWindows, Some(10)),
        (unverified, Reason::UnverifiedLimit, Some(10)),
    ];
    for (cache, reason, age) in cases {
        assert_eq!(cache.reason(AT), reason);
        assert_eq!(cache.age(AT), age, "{reason:?}");
        // The reason agrees with what selection uses.
        assert_eq!(
            cache.used(AT).is_some(),
            reason == Reason::Fresh,
            "{reason:?}"
        );
    }
}

#[test]
fn reasons_health_and_errors_serialize_as_the_documented_strings() {
    let names: Vec<_> = [
        Reason::Fresh,
        Reason::NeverFetched,
        Reason::Error,
        Reason::UnverifiedLimit,
        Reason::Stale,
        Reason::ResetPassed,
        Reason::NoWindows,
    ]
    .iter()
    .map(|r| serde_json::to_value(r).unwrap())
    .collect();
    assert_eq!(
        names,
        [
            "fresh",
            "never-fetched",
            "error",
            "unverified-limit",
            "stale",
            "reset-passed",
            "no-windows"
        ]
    );
    let health: Vec<_> = [
        Health::Healthy,
        Health::Exhausted,
        Health::NeedsLogin,
        Health::Stale,
    ]
    .iter()
    .map(|h| serde_json::to_value(h).unwrap())
    .collect();
    assert_eq!(health, ["healthy", "exhausted", "needs-login", "stale"]);
    let errors: Vec<_> = [
        ReadError::NeedsLogin,
        ReadError::ProviderLimit,
        ReadError::ScreenUnrecognized,
        ReadError::Timeout,
        ReadError::HarnessFailed,
    ]
    .iter()
    .map(|e| serde_json::to_value(e).unwrap())
    .collect();
    assert_eq!(
        errors,
        [
            "needs-login",
            "provider-limit",
            "screen-unrecognized",
            "timeout",
            "harness-failed"
        ]
    );
}

#[test]
fn health_of_each_kind_of_reading() {
    let fresh = reading(AT, vec![weekly(40.0, Some(AT + 60))]);
    assert_eq!(fresh.health(AT), Health::Healthy);
    assert_eq!(
        reading(AT, vec![weekly(100.0, Some(AT + 60))]).health(AT),
        Health::Exhausted
    );
    assert_eq!(
        fresh.failed(ReadError::ProviderLimit).health(AT),
        Health::Exhausted
    );
    assert_eq!(
        fresh.failed(ReadError::NeedsLogin).health(AT),
        Health::NeedsLogin
    );
    assert_eq!(fresh.failed(ReadError::Timeout).health(AT), Health::Stale);
    assert_eq!(Cached::default().health(AT), Health::Stale);
    // A four-day-old reading is stale, whatever it said.
    let old = reading(AT - 4 * 86_400, vec![weekly(20.0, Some(AT + 60))]);
    assert_eq!(old.health(AT), Health::Stale);
    assert!(fresh.failed(ReadError::NeedsLogin).unusable(AT));
    assert!(!fresh.unusable(AT));
}

#[test]
fn a_reading_stays_fresh_for_its_poll_interval() {
    let old = Cached::default();
    let read = old.observed(usage(vec![weekly(30.0, Some(AT + 9_000))]), AT, 900);
    assert_eq!(read.fresh_until, Some(AT + 900));
    assert_eq!(read.used(AT + 900), Some(30.0));
    assert_eq!(read.used(AT + 901), None);
    // Never shorter than STALE_AFTER.
    let short = old.observed(usage(vec![weekly(30.0, None)]), AT, 60);
    assert_eq!(short.fresh_until, Some(AT + STALE_AFTER));
}

#[test]
fn partial_success_preserves_each_unverified_hard_limit() {
    let full = usage(vec![
        window("session", 100.0, None, 300),
        weekly(100.0, Some(1200)),
        window("weekly-model", 100.0, None, WEEK_MINUTES),
    ]);
    let partial = usage(vec![window("session", 39.0, None, 300)]);
    let usable = usage(vec![
        window("session", 39.0, None, 300),
        weekly(80.0, None),
        window("weekly-model", 50.0, None, WEEK_MINUTES),
    ]);
    let old = Cached::default().observed(full, 1000, 0);
    let partial = old.observed(partial.clone(), 1100, 0);
    assert_eq!(partial.used(1100), None);
    assert_eq!(partial.usage.windows.len(), 1);
    assert_eq!(partial.reset_times().min(), Some(1200));
    // It survives a round trip through storage.
    let partial: Cached = serde_json::from_value(serde_json::to_value(&partial).unwrap()).unwrap();
    let still_missing = partial.observed(usage(vec![window("session", 39.0, None, 300)]), 1200, 0);
    assert_eq!(still_missing.used(1200), None);
    assert_eq!(still_missing.health(1200), Health::Exhausted);
    let failed = still_missing.failed(ReadError::Timeout);
    assert_eq!(failed.used(1210), None);
    let usable = failed.observed(usable, 1250, 0);
    assert_eq!(usable.used(1250), Some(80.0));
    assert!(usable.unverified_limits.is_empty());
}

#[test]
fn replaying_an_older_observation_cannot_clear_a_newer_hard_limit() {
    let limited = reading(1200, vec![weekly(100.0, Some(2000))]);
    let old_reading = usage(vec![weekly(40.0, Some(2000))]);
    let replayed = limited.observed(old_reading.clone(), 1100, 0);
    assert_eq!(replayed.used(1200), None);
    let replayed_again = replayed.observed(old_reading.clone(), 1100, 0);
    assert_eq!(replayed_again.used(1200), None);
    let newer = replayed_again.observed(old_reading, 1201, 0);
    assert_eq!(newer.used(1201), Some(40.0));
}

#[test]
fn limit_block_reports_blocked_accounts_and_when_they_free_up() {
    let at = 1_800_000_000;
    let cache = |windows: Vec<Window>| reading(at, windows);
    assert_eq!(
        cache(vec![weekly(99.0, Some(at + 10))]).limit_block(at),
        None
    );
    assert_eq!(
        cache(vec![
            weekly(100.0, Some(at + 50)),
            window("session", 100.0, Some(at + 20), 300),
        ])
        .limit_block(at),
        Some(Some(at + 50))
    );
    assert_eq!(cache(vec![weekly(100.0, None)]).limit_block(at), Some(None));
    // A passed reset no longer blocks.
    assert_eq!(cache(vec![weekly(100.0, Some(at))]).limit_block(at), None);
    let limited = cache(vec![weekly(40.0, Some(at + 10))]).failed(ReadError::ProviderLimit);
    assert_eq!(limited.limit_block(at), Some(None));
}

#[test]
fn the_weekly_window_prefers_the_account_wide_one() {
    let u = usage(vec![
        window("weekly-model", 10.0, Some(AT + 100), WEEK_MINUTES),
        weekly(20.0, Some(AT + 500)),
        window("session", 90.0, Some(AT + 50), 300),
    ]);
    assert_eq!(u.weekly_reset(AT), Some(AT + 500));
    // Only model windows: the soonest stands in.
    let models = usage(vec![
        window("weekly-b", 10.0, Some(AT + 900), WEEK_MINUTES),
        window("weekly-a", 10.0, Some(AT + 100), WEEK_MINUTES),
    ]);
    assert_eq!(models.weekly_reset(AT), Some(AT + 100));
    // A passed or unknown reset is no running weekly window.
    assert_eq!(usage(vec![weekly(1.0, Some(AT))]).weekly_reset(AT), None);
    assert_eq!(usage(vec![weekly(1.0, None)]).weekly_reset(AT), None);
    assert_eq!(u.used(AT), Some(90.0));
    assert_eq!(u.used(AT + 50), None);
}

#[test]
fn reset_credits_are_usable_only_while_available_and_unexpired() {
    let credit = |status, expires_at| ResetCredit {
        id: "c1".into(),
        status,
        expires_at,
        title: None,
        description: None,
    };
    assert!(credit(CreditStatus::Available, None).usable(AT));
    assert!(credit(CreditStatus::Available, Some(AT + 1)).usable(AT));
    assert!(!credit(CreditStatus::Available, Some(AT)).usable(AT));
    for status in [
        CreditStatus::Redeeming,
        CreditStatus::Redeemed,
        CreditStatus::Unknown,
    ] {
        assert!(!credit(status, None).usable(AT));
    }
}

#[test]
fn readings_are_checked_against_the_parser_contract() {
    let ok = usage(vec![
        window("session", 0.0, None, 300),
        weekly(100.0, Some(AT)),
        window("weekly-model", 50.0, None, WEEK_MINUTES),
    ]);
    assert_eq!(ok.check(), Ok(()));
    assert_eq!(Usage::default().check(), Ok(()));
    let bad = |windows| usage(windows).check();
    assert_eq!(
        bad(vec![weekly(1.0, None), weekly(2.0, None)]),
        Err(UsageError::DuplicateName)
    );
    assert_eq!(
        bad(vec![window("", 1.0, None, 300)]),
        Err(UsageError::EmptyName)
    );
    for p in [-0.1, 100.1, f64::NAN, f64::INFINITY] {
        assert_eq!(bad(vec![weekly(p, None)]), Err(UsageError::Percent), "{p}");
    }
    assert_eq!(
        bad(vec![window("weekly", 1.0, None, 300)]),
        Err(UsageError::WeeklyDuration)
    );
}
