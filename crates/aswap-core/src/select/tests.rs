//! Ported from crates/aswap/tests/usage.rs, tests/auto_swap_failover.rs and
//! #53's policy tests, against core types.
use super::*;
use crate::{
    account::KindId,
    usage::{ReadError, Usage, WEEK_MINUTES, Window},
};

fn id(label: &str) -> AccountId {
    AccountId::new(label).unwrap()
}
fn account(label: &str) -> Account {
    Account {
        id: id(label),
        kind: KindId::new("fake").unwrap(),
        label: label.into(),
        identity: None,
        reserved: false,
    }
}
fn observation(p: f64, at: u64) -> Cached {
    Cached {
        usage: Usage {
            windows: vec![Window {
                name: "session".into(),
                used_percent: p,
                resets_at: None,
                duration_minutes: Some(300),
            }],
            ..Default::default()
        },
        fetched_at: at,
        ..Default::default()
    }
}
fn weekly(p: f64, reset: Option<u64>, at: u64) -> Cached {
    let mut c = observation(p, at);
    c.usage.windows.push(Window {
        name: "weekly".into(),
        used_percent: p,
        resets_at: reset,
        duration_minutes: Some(WEEK_MINUTES),
    });
    c
}
fn policy(prefer: Prefer, last_switch: u64) -> Policy {
    Policy {
        prefer,
        last_switch,
        ..Default::default()
    }
}
fn pick(
    current: &str,
    entries: &[(Account, Cached)],
    policy: &Policy,
    at: u64,
    limited: bool,
) -> Option<String> {
    choose(&id(current), entries, policy, at, limited, None).map(|a| a.label.clone())
}

#[test]
fn reserved_accounts_are_excluded_from_quota_and_launch_preference_unless_pinned() {
    let at = 1000;
    let mut entries = [
        (account("current"), weekly(100.0, Some(9000), at)),
        (account("held"), weekly(1.0, Some(2000), at)),
        (account("other"), weekly(95.0, Some(5000), at)),
    ];
    entries[1].0.reserved = true;
    for prefer in [Prefer::Headroom, Prefer::WeeklyReset] {
        let p = policy(prefer, 0);
        assert_eq!(
            pick("current", &entries, &p, at, true).as_deref(),
            Some("other")
        );
        assert_eq!(
            choose(&id("current"), &entries, &p, at, true, Some(&id("held")))
                .map(|a| a.label.as_str()),
            Some("held")
        );
    }
    entries[0].1 = weekly(20.0, Some(9000), at);
    let p = Policy::default();
    assert!(prefer_at_launch(&id("current"), &entries, &p, at).is_none());
    entries[1].0.reserved = false;
    assert_eq!(
        prefer_at_launch(&id("current"), &entries, &p, at).map(|a| a.label.as_str()),
        Some("held")
    );
}

#[test]
fn a_run_on_an_account_reserved_for_another_pin_moves() {
    let at = 1000;
    let mut entries = [
        (account("current"), weekly(10.0, Some(9000), at)),
        (account("other"), weekly(20.0, Some(5000), at)),
    ];
    entries[0].0.reserved = true;
    assert_eq!(
        pick("current", &entries, &Policy::default(), at, false).as_deref(),
        Some("other")
    );
    // Pinned to it, it stays.
    assert!(
        choose(
            &id("current"),
            &entries,
            &Policy::default(),
            at,
            false,
            Some(&id("current"))
        )
        .is_none()
    );
}

#[test]
fn selection_cooldown_hysteresis_and_stale_safety() {
    let entries = vec![
        (account("a"), observation(91.0, 1000)),
        (account("b"), observation(70.0, 1000)),
        (account("c"), observation(30.0, 1000)),
    ];
    assert_eq!(
        pick("a", &entries, &Policy::default(), 1000, false).as_deref(),
        Some("c")
    );
    // Within the cooldown.
    assert!(pick("a", &entries, &policy(Prefer::Headroom, 900), 1000, false).is_none());
    // A passed freshness deadline: no usable reading, no move for headroom.
    assert!(pick("a", &entries, &Policy::default(), 1700, false).is_none());
    // Under the threshold.
    assert!(pick("b", &entries, &Policy::default(), 1000, false).is_none());
    // A limit moves it at once, cooldown or not.
    assert_eq!(
        pick("b", &entries, &policy(Prefer::Headroom, 900), 1000, true).as_deref(),
        Some("c")
    );
}

#[test]
fn hysteresis_needs_ten_points() {
    let entries = vec![
        (account("a"), observation(91.0, 1000)),
        (account("b"), observation(81.5, 1000)),
    ];
    assert!(pick("a", &entries, &Policy::default(), 1000, false).is_none());
    let entries = vec![
        (account("a"), observation(91.0, 1000)),
        (account("b"), observation(81.0, 1000)),
    ];
    assert_eq!(
        pick("a", &entries, &Policy::default(), 1000, false).as_deref(),
        Some("b")
    );
}

#[test]
fn an_unverified_limit_moves_the_run_to_a_verified_account() {
    let limited = weekly(100.0, Some(1200), 1000);
    let still_missing = limited.observed(observation(39.0, 0).usage, 1200, 0);
    assert_eq!(still_missing.used(1200), None);
    let entries = [
        (account("current"), still_missing),
        (account("verified"), observation(95.0, 1200)),
    ];
    // Out of usage: the last resort takes 95 % though the cooldown runs.
    assert_eq!(
        pick(
            "current",
            &entries,
            &policy(Prefer::Headroom, 1200),
            1200,
            false
        )
        .as_deref(),
        Some("verified")
    );
}

#[test]
fn exhausted_accounts_use_remaining_quota_above_the_soft_threshold() {
    let entries = vec![
        (account("full"), weekly(100.0, Some(9000), 1000)),
        (account("soon"), weekly(97.0, Some(2000), 1000)),
        (account("room"), weekly(93.0, Some(5000), 1000)),
        (account("also-full"), weekly(100.0, Some(1500), 1000)),
    ];
    for limited in [false, true] {
        for prefer in [Prefer::WeeklyReset, Prefer::Headroom] {
            assert_eq!(
                pick("full", &entries, &policy(prefer, 999), 1000, limited).as_deref(),
                Some("room")
            );
        }
    }
    // Crossing the soft threshold alone must not churn accounts above it.
    assert!(pick("soon", &entries, &Policy::default(), 1000, false).is_none());
    // Unknown, stale, failed and exhausted readings are never fallback targets.
    let mut unavailable = entries.clone();
    unavailable[1].1.error = Some(ReadError::ProviderLimit);
    unavailable[2].1.fetched_at = 1;
    assert!(pick("full", &unavailable, &Policy::default(), 1000, true).is_none());
    let mut preferred = entries;
    preferred.push((account("below"), weekly(80.0, Some(8000), 1000)));
    assert_eq!(
        pick("full", &preferred, &Policy::default(), 1000, true).as_deref(),
        Some("below")
    );
}

#[test]
fn last_resort_uses_headroom_even_when_weekly_reset_is_preferred() {
    let full = weekly(100.0, Some(9000), 1000).failed(ReadError::ProviderLimit);
    let entries = vec![
        (account("full"), full),
        (account("soon"), weekly(97.0, Some(2000), 1000)),
        (account("room"), weekly(90.0, Some(5000), 1000)),
    ];
    assert_eq!(
        pick(
            "full",
            &entries,
            &policy(Prefer::WeeklyReset, 999),
            1000,
            true
        )
        .as_deref(),
        Some("room")
    );
}

#[test]
fn weekly_reset_preference_ranks_and_moves_launches() {
    let entries = vec![
        (account("a"), weekly(95.0, Some(9000), 1000)),
        (account("b"), weekly(10.0, Some(8000), 1000)),
        (account("c"), weekly(60.0, Some(3000), 1000)),
        (account("d"), weekly(5.0, None, 1000)),
        (account("e"), weekly(20.0, Some(2000), 1000)),
    ];
    let full = &entries[..4];
    // Headroom picks the emptiest; weekly-reset the soonest reset.
    assert_eq!(
        pick("a", full, &policy(Prefer::Headroom, 0), 1000, false).as_deref(),
        Some("d")
    );
    assert_eq!(
        pick("a", full, &policy(Prefer::WeeklyReset, 0), 1000, false).as_deref(),
        Some("c")
    );
    // Over the threshold stays ineligible even when it resets soonest.
    let over = vec![
        (account("a"), weekly(95.0, Some(9000), 1000)),
        (account("b"), weekly(92.0, Some(2000), 1000)),
        (account("c"), weekly(40.0, Some(5000), 1000)),
    ];
    assert_eq!(
        pick("a", &over, &Policy::default(), 1000, false).as_deref(),
        Some("c")
    );
    // Launch preference: never under headroom; only to a strictly sooner reset.
    let launch = |current: &str, prefer, at| {
        prefer_at_launch(&id(current), &entries, &policy(prefer, 0), at).map(|a| a.label.clone())
    };
    assert!(launch("b", Prefer::Headroom, 1000).is_none());
    assert_eq!(launch("b", Prefer::WeeklyReset, 1000).as_deref(), Some("e"));
    assert!(launch("e", Prefer::WeeklyReset, 1000).is_none());
    assert_eq!(launch("d", Prefer::WeeklyReset, 1000).as_deref(), Some("e"));
    // A passed reset makes the reading unusable, so it is no candidate.
    assert!(launch("b", Prefer::WeeklyReset, 2500).is_none());
}

#[test]
fn a_session_limit_moves_away_even_without_the_run_saying_so() {
    let at = 1_800_000_000;
    let resets_at = at + 86_400;
    let fresh = |p, fetched, reset| {
        let mut c = weekly(p, Some(reset), fetched);
        c.usage.windows.remove(0);
        c
    };
    // The account hit its limit in some session; its last reading said 45 %.
    let current = fresh(45.0, at - 300, resets_at).failed(ReadError::ProviderLimit);
    let entries = vec![
        (account("a"), current),
        (account("b"), fresh(20.0, at - 60, resets_at + 3_600)),
    ];
    assert_eq!(
        pick("a", &entries, &Policy::default(), at, false).as_deref(),
        Some("b")
    );
    // Its login gone: the same.
    let gone = fresh(10.0, at - 300, resets_at).failed(ReadError::NeedsLogin);
    let entries = vec![
        (account("a"), gone),
        (account("b"), fresh(30.0, at - 60, resets_at + 3_600)),
    ];
    assert_eq!(
        pick("a", &entries, &Policy::default(), at, false).as_deref(),
        Some("b")
    );
}

#[test]
fn a_limited_account_is_never_a_fallback() {
    let at = 1_800_000_000;
    let current = weekly(100.0, Some(at + 86_400), at - 60).failed(ReadError::ProviderLimit);
    let also = weekly(10.0, Some(at + 86_400), at - 60).failed(ReadError::ProviderLimit);
    let entries = vec![(account("a"), current), (account("b"), also)];
    assert!(pick("a", &entries, &Policy::default(), at, true).is_none());
}

#[test]
fn a_stale_account_moves_to_a_fresh_one_unless_pinned() {
    let at = 1_800_000_000;
    let stale = weekly(20.0, Some(at + 86_400), at - 4 * 86_400);
    assert_eq!(stale.health(at), Health::Stale);
    let fresh = weekly(11.0, Some(at + 90_000), at - 60);
    assert_eq!(fresh.health(at), Health::Healthy);
    let entries = vec![(account("stale"), stale), (account("fresh"), fresh)];
    assert_eq!(
        pick("stale", &entries, &Policy::default(), at, false).as_deref(),
        Some("fresh")
    );
    assert!(
        choose(
            &id("stale"),
            &entries,
            &Policy::default(),
            at,
            false,
            Some(&id("stale"))
        )
        .is_none()
    );
    // Never read at all is no reason to move.
    let entries = vec![
        (account("new"), Cached::default()),
        (account("fresh"), weekly(11.0, Some(at + 90_000), at - 60)),
    ];
    assert!(pick("new", &entries, &Policy::default(), at, false).is_none());
}

#[test]
fn an_unknown_current_account_chooses_nothing() {
    let entries = vec![(account("a"), observation(10.0, 1000))];
    assert!(pick("missing", &entries, &Policy::default(), 1000, true).is_none());
    assert!(prefer_at_launch(&id("missing"), &entries, &Policy::default(), 1000).is_none());
}

fn numbers(used: f64, weekly_reset: Option<u64>) -> Candidate {
    Candidate {
        used: Some(used),
        weekly_reset,
    }
}

#[test]
fn the_numeric_rule_alone() {
    let candidates = [
        numbers(30., None),
        numbers(79., None),
        numbers(81., None),
        numbers(100., None),
        Candidate {
            used: None,
            weekly_reset: Some(1),
        },
    ];
    let select = |cooling, current, force, pinned| Select {
        current,
        threshold: 80.,
        prefer: Prefer::Headroom,
        cooling,
        pinned,
        force,
    };
    assert_eq!(
        select(false, Some(85.), Force::None, false).pick(&candidates),
        Some(0)
    );
    assert_eq!(
        select(true, Some(85.), Force::None, false).pick(&candidates),
        None
    );
    assert_eq!(
        select(false, Some(75.), Force::None, false).pick(&candidates),
        None
    );
    assert_eq!(
        select(false, None, Force::None, false).pick(&candidates),
        None
    );
    assert_eq!(
        select(false, Some(85.), Force::None, true).pick(&candidates),
        None
    );
    // Forced, the cooldown and the pin no longer hold it.
    assert_eq!(
        select(true, None, Force::Stale, false).pick(&candidates),
        Some(0)
    );
    assert_eq!(
        select(true, Some(50.), Force::Exhausted, true).pick(&candidates),
        Some(0)
    );
    // Only over the threshold: stale finds nothing, exhausted the last resort.
    let over = [numbers(81., None), numbers(99., None), numbers(100., None)];
    assert_eq!(select(false, None, Force::Stale, false).pick(&over), None);
    assert_eq!(
        select(false, None, Force::Exhausted, false).pick(&over),
        Some(0)
    );
    assert_eq!(select(false, None, Force::Exhausted, false).pick(&[]), None);
    // Weekly-reset ranking: soonest known reset, then use, then order.
    let weekly = [
        numbers(10., None),
        numbers(50., Some(300)),
        numbers(20., Some(300)),
        numbers(5., Some(900)),
    ];
    let mut s = select(false, None, Force::Exhausted, false);
    s.prefer = Prefer::WeeklyReset;
    assert_eq!(s.pick(&weekly), Some(2));
    assert_eq!(earlier_reset(&weekly, 80., Some(301)), Some(2));
    assert_eq!(earlier_reset(&weekly, 80., Some(300)), None);
    assert_eq!(earlier_reset(&weekly, 80., None), Some(2));
    assert_eq!(earlier_reset(&[numbers(10., None)], 80., None), None);
}

#[test]
fn policy_defaults_and_wire_names() {
    let p = Policy::default();
    assert_eq!(p.threshold, 90.0);
    assert_eq!(p.prefer, Prefer::WeeklyReset);
    assert_eq!(
        serde_json::to_value(Prefer::WeeklyReset).unwrap(),
        "weekly-reset"
    );
    assert_eq!(serde_json::to_value(Prefer::Headroom).unwrap(), "headroom");
}
