use super::*;

fn id(s: &str) -> AccountId {
    AccountId::new(s).unwrap()
}
fn kind() -> KindId {
    KindId::new("fake").unwrap()
}
fn pool(name: &str, used: f64) -> Pool {
    Pool {
        account: Account {
            id: id(name),
            kind: kind(),
            label: format!("label-{name}"),
            identity: None,
            reserved: false,
        },
        reading: Candidate {
            used: Some(used),
            weekly_reset: None,
        },
        families: BTreeMap::new(),
        models: None,
        blocked: false,
        needs_login: false,
        load: 0,
    }
}
fn run(n: u32, on: Option<&str>) -> Run<u32> {
    Run {
        id: n,
        kind: kind(),
        account: on.map(id),
        mode: Mode::Auto,
        force: Force::Exhausted,
        last_switch: 0,
        rejected: BTreeSet::new(),
        model: None,
        family: None,
        policy: HostPolicy::default(),
    }
}
const AT: u64 = 1_900_000_000;
fn settings(debit: f64, prefer: Prefer) -> BTreeMap<KindId, Settings> {
    BTreeMap::from([(
        kind(),
        Settings {
            spread_debit: debit,
            prefer,
            ..Default::default()
        },
    )])
}
fn headroom() -> BTreeMap<KindId, Settings> {
    settings(DEFAULT_SPREAD_DEBIT, Prefer::Headroom)
}
fn to(plan: &Plan<u32>, run: u32) -> Option<String> {
    match plan.outcome(&run)? {
        Outcome::Move { to, .. } => Some(to.to_string()),
        _ => None,
    }
}
fn blocked(mut p: Pool) -> Pool {
    p.blocked = true;
    p
}
fn counts(plan: &Plan<u32>) -> BTreeMap<String, usize> {
    let mut n = BTreeMap::new();
    for s in &plan.steps {
        if let Outcome::Move { to, .. } = &s.outcome {
            *n.entry(to.to_string()).or_default() += 1;
        }
    }
    n
}

#[test]
fn a_fan_out_spreads_by_debited_headroom() {
    // A is blocked; B has 10 % used, C 30 %. With a 10-point debit B takes
    // runs until its debited use passes C's (ties go to the earlier one).
    let pool = vec![blocked(pool("a", 100.0)), pool("b", 10.0), pool("c", 30.0)];
    let runs: Vec<_> = (1..=4).map(|n| run(n, Some("a"))).collect();
    let plan = assign(&runs, &pool, &headroom(), AT);
    assert_eq!(
        counts(&plan),
        BTreeMap::from([("b".into(), 3), ("c".into(), 1)])
    );
    // Without a debit every run herds onto the best account.
    let plan = assign(&runs, &pool, &settings(0.0, Prefer::Headroom), AT);
    assert_eq!(counts(&plan), BTreeMap::from([("b".into(), 4)]));
}

#[test]
fn live_load_and_aliases_count_as_debit() {
    let mut b = pool("b", 10.0);
    b.load = 3; // debited 40
    let plan = assign(
        &[run(1, Some("a"))],
        &[blocked(pool("a", 100.0)), b.clone(), pool("c", 30.0)],
        &headroom(),
        AT,
    );
    assert_eq!(to(&plan, 1).as_deref(), Some("c"));
    // An alias of B (same identity) carries B's load.
    let ident = IdentityHash::new("sha256:same").unwrap();
    b.account.identity = Some(ident.clone());
    let mut b2 = pool("b2", 10.0);
    b2.account.identity = Some(ident);
    let plan = assign(
        &[run(1, Some("a"))],
        &[blocked(pool("a", 100.0)), b, b2, pool("c", 30.0)],
        &headroom(),
        AT,
    );
    assert_eq!(to(&plan, 1).as_deref(), Some("c"));
}

#[test]
fn weekly_reset_prefers_the_soonest_reset_under_the_threshold() {
    let mut b = pool("b", 50.0);
    b.reading.weekly_reset = Some(AT + 3_600);
    let mut c = pool("c", 10.0);
    c.reading.weekly_reset = Some(AT + 86_400);
    let pool = vec![blocked(pool("a", 100.0)), b, c];
    let runs: Vec<_> = (1..=6).map(|n| run(n, Some("a"))).collect();
    let plan = assign(&runs, &pool, &settings(10.0, Prefer::WeeklyReset), AT);
    // B (resets first) takes runs while 50 + 10n stays under 90: four,
    // then C.
    assert_eq!(
        counts(&plan),
        BTreeMap::from([("b".into(), 4), ("c".into(), 2)])
    );
    // Headroom ignores the reset.
    let plan = assign(&runs[..1], &pool, &settings(10.0, Prefer::Headroom), AT);
    assert_eq!(to(&plan, 1).as_deref(), Some("c"));
}

#[test]
fn last_resort_then_wait() {
    // Nothing under 90 % after the debit: the least debited among accounts
    // whose raw use is under 100 %, however loaded.
    let fleet = vec![blocked(pool("a", 100.0)), pool("b", 92.0), pool("c", 95.0)];
    let runs: Vec<_> = (1..=3).map(|n| run(n, Some("a"))).collect();
    let plan = assign(&runs, &fleet, &headroom(), AT);
    assert_eq!(
        plan.outcome(&1),
        Some(&Outcome::Move {
            to: id("b"),
            last_resort: true
        })
    );
    assert_eq!(to(&plan, 2).as_deref(), Some("c"));
    assert_eq!(to(&plan, 3).as_deref(), Some("b"));
    // Raw use at 100 % is no quota: wait.
    let plan = assign(
        &runs[..1],
        &[blocked(pool("a", 100.0)), pool("b", 100.0)],
        &headroom(),
        AT,
    );
    assert_eq!(plan.outcome(&1), Some(&Outcome::Wait));
}

#[test]
fn the_debit_never_refuses_an_account_with_quota_left() {
    // One account at 0 % with ten live runs (debited 100): a launch still
    // lands on it, as the last resort.
    let mut only = pool("a", 0.0);
    only.load = 10;
    let plan = assign(&[run(1, None)], &[only], &headroom(), AT);
    assert_eq!(
        plan.outcome(&1),
        Some(&Outcome::Move {
            to: id("a"),
            last_resort: true
        })
    );
    // A blocked run moves to B at 20 % with eight runs on it.
    let mut b = pool("b", 20.0);
    b.load = 8;
    let plan = assign(
        &[run(1, Some("x"))],
        &[blocked(pool("x", 100.0)), b],
        &headroom(),
        AT,
    );
    assert_eq!(to(&plan, 1).as_deref(), Some("b"));
}

#[test]
fn pinned_launches_start_on_their_pin() {
    let fleet = vec![pool("x", 50.0), pool("b", 10.0)];
    for mode in [Mode::Pinned(id("x")), Mode::PinnedAuto(id("x"))] {
        let mut r = run(1, None);
        r.mode = mode;
        let plan = assign(&[r], &fleet, &headroom(), AT);
        assert_eq!(
            plan.outcome(&1),
            Some(&Outcome::Move {
                to: id("x"),
                last_resort: false
            })
        );
    }
    // The pin excluded: a plain pin waits, `--auto` is placed normally.
    let fleet = vec![blocked(pool("x", 50.0)), pool("b", 10.0)];
    let mut r = run(1, None);
    r.mode = Mode::Pinned(id("x"));
    assert_eq!(
        assign(&[r.clone()], &fleet, &headroom(), AT).outcome(&1),
        Some(&Outcome::Wait)
    );
    r.mode = Mode::PinnedAuto(id("x"));
    assert_eq!(
        to(&assign(&[r], &fleet, &headroom(), AT), 1).as_deref(),
        Some("b")
    );
}

#[test]
fn a_pinned_launch_carries_load_for_later_runs() {
    // The pinned launch is placed first (one destination), whatever the
    // input order, so the auto launch sees B debited to 20 and takes C.
    let fleet = vec![pool("b", 10.0), pool("c", 15.0)];
    for mode in [Mode::Pinned(id("b")), Mode::PinnedAuto(id("b"))] {
        let mut pinned = run(1, None);
        pinned.mode = mode;
        let plan = assign(&[run(2, None), pinned], &fleet, &headroom(), AT);
        assert_eq!(plan.steps[0].run, 1);
        assert_eq!(to(&plan, 1).as_deref(), Some("b"));
        assert_eq!(to(&plan, 2).as_deref(), Some("c"));
        // The trace shows what the pin looked like when it was placed.
        assert_eq!(plan.steps[0].eligible.len(), 2);
        assert_eq!(plan.steps[0].eligible[0].debited, Some(10.0));
    }
}

#[test]
fn rejecting_an_account_rejects_its_aliases() {
    let same = IdentityHash::new("sha256:same").unwrap();
    let mut b = pool("b", 10.0);
    b.account.identity = Some(same.clone());
    let mut b2 = pool("b2", 10.0);
    b2.account.identity = Some(same);
    let pool = vec![blocked(pool("a", 100.0)), b, b2, pool("c", 60.0)];
    let mut r = run(1, Some("a"));
    r.rejected.insert(id("b"));
    let plan = assign(&[r], &pool, &headroom(), AT);
    assert_eq!(to(&plan, 1).as_deref(), Some("c"));
    assert!(
        plan.steps[0]
            .excluded
            .contains(&(id("b2"), Exclusion::Rejected))
    );
}

#[test]
fn settings_are_checked_and_clamped() {
    assert_eq!(Settings::default().check(), Ok(()));
    let bad = |threshold, spread_debit| Settings {
        threshold,
        spread_debit,
        prefer: Prefer::Headroom,
    };
    assert_eq!(bad(101.0, 10.0).check(), Err(SettingsError::Threshold));
    assert_eq!(bad(f64::NAN, 10.0).check(), Err(SettingsError::Threshold));
    assert_eq!(bad(90.0, -1.0).check(), Err(SettingsError::SpreadDebit));
    assert_eq!(
        bad(90.0, f64::INFINITY).check(),
        Err(SettingsError::SpreadDebit)
    );
    assert_eq!(
        bad(f64::NAN, f64::NAN).clamped(),
        bad(DEFAULT_THRESHOLD, DEFAULT_SPREAD_DEBIT)
    );
    assert_eq!(bad(150.0, -5.0).clamped(), bad(100.0, 0.0));
    // A negative debit never herds: it counts as zero.
    let pool = vec![blocked(pool("a", 100.0)), pool("b", 10.0), pool("c", 30.0)];
    let runs: Vec<_> = (1..=4).map(|n| run(n, Some("a"))).collect();
    let plan = assign(&runs, &pool, &settings(-50.0, Prefer::Headroom), AT);
    assert_eq!(counts(&plan), BTreeMap::from([("b".into(), 4)]));
}

#[test]
fn exclusions_are_reported_with_fixed_reasons() {
    let mut reserved = pool("r", 0.0);
    reserved.account.reserved = true;
    let mut login = pool("l", 0.0);
    login.needs_login = true;
    let mut model = pool("m", 0.0);
    model.models = Some(BTreeSet::from(["other".to_string()]));
    let mut other_kind = pool("o", 0.0);
    other_kind.account.kind = KindId::new("other").unwrap();
    let mut denied = pool("d", 0.0);
    denied.account.label = "team-b".into();
    let pool = vec![
        blocked(pool("a", 100.0)),
        blocked(pool("x", 0.0)),
        reserved,
        login,
        pool("j", 0.0),
        model,
        denied,
        other_kind,
        pool("ok", 50.0),
    ];
    let mut r = run(1, Some("a"));
    r.rejected.insert(id("j"));
    r.model = Some("big".into());
    r.policy.deny.push("fake:team-*".into());
    let plan = assign(&[r], &pool, &headroom(), AT);
    let step = &plan.steps[0];
    assert_eq!(
        step.outcome,
        Outcome::Move {
            to: id("ok"),
            last_resort: false
        }
    );
    assert_eq!(
        step.excluded,
        vec![
            (id("a"), Exclusion::Current),
            (id("x"), Exclusion::Blocked),
            (id("r"), Exclusion::Reserved),
            (id("l"), Exclusion::NeedsLogin),
            (id("j"), Exclusion::Rejected),
            (id("m"), Exclusion::Model),
            (id("d"), Exclusion::Policy),
        ]
    );
    assert_eq!(step.eligible.len(), 1, "other kinds are not candidates");
}

#[test]
fn unknown_models_are_eligible_and_known_ones_must_match() {
    let mut m = pool("m", 0.0);
    m.models = Some(BTreeSet::from(["big".to_string()]));
    let mut r = run(1, Some("a"));
    r.model = Some("big".into());
    let plan = assign(
        &[r],
        &[blocked(pool("a", 100.0)), m, pool("u", 0.0)],
        &headroom(),
        AT,
    );
    assert!(
        plan.steps[0]
            .excluded
            .iter()
            .all(|(_, why)| *why == Exclusion::Current)
    );
}

#[test]
fn a_reserved_account_serves_only_its_own_pin() {
    let mut r = pool("r", 0.0);
    r.account.reserved = true;
    let pool = vec![blocked(pool("a", 100.0)), r, pool("b", 60.0)];
    let mut pinned = run(1, None);
    pinned.mode = Mode::PinnedAuto(id("r"));
    let plan = assign(&[run(2, None), pinned], &pool, &headroom(), AT);
    assert_eq!(to(&plan, 1).as_deref(), Some("r"));
    assert_eq!(to(&plan, 2).as_deref(), Some("b"));
}

#[test]
fn pinned_runs_are_told_not_moved() {
    let mut r = run(1, Some("a"));
    r.mode = Mode::Pinned(id("a"));
    let plan = assign(
        &[r],
        &[blocked(pool("a", 100.0)), pool("b", 0.0)],
        &headroom(),
        AT,
    );
    assert_eq!(plan.outcome(&1), Some(&Outcome::Told));
}

#[test]
fn most_constrained_runs_are_placed_first() {
    // Run 2 can use only B; run 1 either. In input order run 1 would take
    // B and push run 2 onto a debited B.
    let pool = vec![blocked(pool("a", 100.0)), pool("b", 10.0), pool("c", 15.0)];
    let mut narrow = run(2, Some("a"));
    narrow.rejected.insert(id("c"));
    let plan = assign(&[run(1, Some("a")), narrow], &pool, &headroom(), AT);
    assert_eq!(plan.steps[0].run, 2);
    assert_eq!(to(&plan, 2).as_deref(), Some("b"));
    assert_eq!(to(&plan, 1).as_deref(), Some("c"));
}

#[test]
fn threshold_crossings_honor_hysteresis_and_cooldown() {
    let mut r = run(1, Some("a"));
    r.force = Force::None;
    // At 92 %: B at 85 % is not 10 points lower; C at 70 % is.
    let close = vec![pool("a", 92.0), pool("b", 85.0)];
    assert_eq!(
        assign(&[r.clone()], &close, &headroom(), AT).outcome(&1),
        Some(&Outcome::Stay)
    );
    let far = vec![pool("a", 92.0), pool("c", 70.0)];
    assert_eq!(
        to(&assign(&[r.clone()], &far, &headroom(), AT), 1).as_deref(),
        Some("c")
    );
    // The debit counts toward the hysteresis: C with two runs is at 90.
    let mut busy = pool("c", 70.0);
    busy.load = 2;
    let plan = assign(&[r.clone()], &[pool("a", 92.0), busy], &headroom(), AT);
    assert_eq!(plan.outcome(&1), Some(&Outcome::Stay));
    // Within the cooldown nobody moves for headroom alone.
    r.last_switch = AT - 100;
    assert_eq!(
        assign(&[r.clone()], &far, &headroom(), AT).outcome(&1),
        Some(&Outcome::Stay)
    );
    // Under the threshold nothing happens.
    r.last_switch = 0;
    assert_eq!(
        assign(&[r], &[pool("a", 80.0), pool("c", 0.0)], &headroom(), AT).outcome(&1),
        Some(&Outcome::Stay)
    );
}

#[test]
fn a_move_frees_its_source_for_later_runs() {
    // Threshold 60. Run 1 leaves A (70 %, its one run) for C (55 %). The
    // launch after it finds nothing under 60 and takes the last resort:
    // A at 70 now that run 1 left (80 if it still counted), before D at 75
    // (it refuses C).
    let mut a = pool("a", 70.0);
    a.load = 1;
    let mut s = headroom();
    s.get_mut(&kind()).unwrap().threshold = 60.0;
    let mut first = run(1, Some("a"));
    first.force = Force::None;
    let mut launch = run(2, None);
    launch.rejected.insert(id("c"));
    let plan = assign(
        &[first, launch],
        &[a, pool("c", 55.0), pool("d", 75.0)],
        &s,
        AT,
    );
    assert_eq!(to(&plan, 1).as_deref(), Some("c"));
    assert_eq!(
        plan.outcome(&2),
        Some(&Outcome::Move {
            to: id("a"),
            last_resort: true
        })
    );
}

#[test]
fn a_family_sees_its_own_reading() {
    let mut b = pool("b", 10.0);
    b.families.insert(
        "big".into(),
        Candidate {
            used: Some(95.0),
            weekly_reset: None,
        },
    );
    let pool = vec![blocked(pool("a", 100.0)), b, pool("c", 50.0)];
    let mut r = run(1, Some("a"));
    r.family = Some("big".into());
    assert_eq!(
        to(&assign(&[r.clone()], &pool, &headroom(), AT), 1).as_deref(),
        Some("c")
    );
    r.family = Some("small".into());
    assert_eq!(
        to(&assign(&[r], &pool, &headroom(), AT), 1).as_deref(),
        Some("b")
    );
}

#[test]
fn launches_are_placed_like_forced_runs() {
    let plan = assign(&[run(1, None)], &[pool("a", 95.0)], &headroom(), AT);
    assert_eq!(
        plan.outcome(&1),
        Some(&Outcome::Move {
            to: id("a"),
            last_resort: true
        })
    );
    let plan = assign(&[run(1, None)], &[pool("a", 100.0)], &headroom(), AT);
    assert_eq!(plan.outcome(&1), Some(&Outcome::Wait));
}

#[test]
fn the_trace_carries_ids_and_numbers_never_labels() {
    let pool = vec![blocked(pool("a", 100.0)), pool("b", 10.0)];
    let plan = assign(&[run(1, Some("a"))], &pool, &headroom(), AT);
    let text = serde_json::to_string(&plan).unwrap();
    assert!(!text.contains("label-"), "{text}");
    assert_eq!(plan.steps[0].eligible[0].debited, Some(10.0));
    let back: Plan<u32> = serde_json::from_str(&text).unwrap();
    assert_eq!(back, plan);
}

#[test]
fn from_cached_reads_the_reading_and_login_state() {
    use crate::usage::{ReadError, Usage, Window};
    let cached = Cached {
        usage: Usage {
            windows: vec![Window {
                name: "session".into(),
                used_percent: 42.0,
                resets_at: None,
                duration_minutes: Some(300),
            }],
            ..Default::default()
        },
        fetched_at: AT,
        ..Default::default()
    };
    let p = Pool::from_cached(pool("a", 0.0).account, &cached, AT, false, 2);
    assert_eq!(p.reading.used, Some(42.0));
    assert!(!p.needs_login);
    assert_eq!(p.load, 2);
    let p = Pool::from_cached(
        p.account,
        &cached.failed(ReadError::NeedsLogin),
        AT,
        false,
        0,
    );
    assert!(p.needs_login);
}

/// A small deterministic generator (xorshift64*), so property cases are
/// reproducible without a dependency.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Spec section 14, tier 1: no account receives more than its share while
/// another eligible one has more debited headroom (under `prefer =
/// headroom`; `weekly-reset` deliberately fills the soonest reset first).
/// Loads are per identity (aliases share one). For the last run placed on
/// each identity, on account `a`, every account `b` eligible for that run
/// with quota left had at least as much debited use then as `a` had, and
/// `b`'s debited use only grows afterwards; so with final loads `L`:
/// `used(a) + d * (L(a) - 1) <= used(b) + d * L(b)`.
#[test]
fn property_no_account_gets_more_than_its_share() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for case in 0..3_000 {
        let accounts = 1 + rng.below(6) as usize;
        let debit = [0.0, 5.0, 10.0, 25.0][rng.below(4) as usize];
        let mut pool_: Vec<Pool> = vec![blocked(pool("src", 100.0))];
        // Up to three identities; aliases share one reading.
        let group_used: Vec<f64> = (0..3).map(|_| rng.below(101) as f64).collect();
        for i in 0..accounts {
            let group = rng.below(5);
            let mut p = if group < 3 {
                let mut p = pool(&format!("p{i}"), group_used[group as usize]);
                p.account.identity = Some(IdentityHash::new(format!("id{group}")).unwrap());
                p
            } else {
                pool(&format!("p{i}"), rng.below(101) as f64)
            };
            p.load = rng.below(4) as u32;
            pool_.push(p);
        }
        let runs: Vec<Run<u32>> = (0..1 + rng.below(12) as u32)
            .map(|n| {
                // A quarter are launches pinned to a random account.
                let mut r = match rng.below(8) {
                    0 | 1 => {
                        let mut r = run(n, None);
                        let pin = id(&format!("p{}", rng.below(accounts as u64)));
                        r.mode = if rng.below(2) == 0 {
                            Mode::Pinned(pin)
                        } else {
                            Mode::PinnedAuto(pin)
                        };
                        r
                    }
                    _ => run(n, Some("src")),
                };
                for i in 0..accounts {
                    if rng.below(5) == 0 {
                        r.rejected.insert(id(&format!("p{i}")));
                    }
                }
                r
            })
            .collect();
        let plan = assign(&runs, &pool_, &settings(debit, Prefer::Headroom), AT);
        let entry = |a: &AccountId| pool_.iter().find(|p| &p.account.id == a).unwrap();
        let key = |a: &AccountId| match &entry(a).account.identity {
            Some(i) => i.as_str().to_string(),
            None => a.to_string(),
        };
        let used = |a: &AccountId| entry(a).reading.used.unwrap();
        // Final loads per identity.
        let mut load: BTreeMap<String, u32> = BTreeMap::new();
        for p in &pool_ {
            *load.entry(key(&p.account.id)).or_default() += p.load;
        }
        // Pinned launches that took their pin are placed before any
        // ranked move; the share holds for the ranked ones.
        let mut last: BTreeMap<String, (AccountId, &Step<u32>)> = BTreeMap::new();
        let mut ranked_yet = false;
        for s in &plan.steps {
            if let Outcome::Move { to, .. } = &s.outcome {
                *load.get_mut(&key(to)).unwrap() += 1;
                let r = runs.iter().find(|r| r.id == s.run).unwrap();
                if r.account.is_none() && r.mode.pin() == Some(to) {
                    assert!(!ranked_yet, "case {case}: a pin placed after a ranked move");
                } else {
                    ranked_yet = true;
                    last.insert(key(to), (to.clone(), s));
                }
            }
        }
        for (k, (a, step)) in &last {
            assert!(used(a) < 100.0, "case {case}: {a} has no quota");
            let mine = used(a) + debit * f64::from(load[k] - 1);
            let r = runs.iter().find(|r| r.id == step.run).unwrap();
            let rejected = rejected_identities(r, &pool_);
            for p in &pool_ {
                let b = &p.account.id;
                if b == a || used(b) >= 100.0 || exclusion(r, &rejected, p).is_some() {
                    continue;
                }
                let theirs = used(b) + debit * f64::from(load[&key(b)]);
                assert!(
                    mine <= theirs,
                    "case {case}: {a} at {mine} while {b} eligible at {theirs}"
                );
            }
        }
        // A forced run waits only when no eligible account has quota left,
        // and never lands on an alias of an account it rejected.
        for s in &plan.steps {
            let r = runs.iter().find(|r| r.id == s.run).unwrap();
            match &s.outcome {
                Outcome::Wait if !matches!(r.mode, Mode::Pinned(_)) => assert!(
                    s.eligible.iter().all(|c| c.used.unwrap() >= 100.0),
                    "case {case}"
                ),
                Outcome::Move { to, .. } => assert!(
                    !rejected_identities(r, &pool_).iter().any(|i| entry(to)
                        .account
                        .identity
                        .as_ref()
                        == Some(i)),
                    "case {case}: {to} is a rejected alias"
                ),
                _ => {}
            }
        }
    }
}

/// Placement never depends on anything but the inputs, and the most
/// constrained runs go first.
#[test]
fn property_deterministic_and_most_constrained_first() {
    let mut rng = Rng(42);
    for _ in 0..500 {
        let mut pool_ = vec![blocked(pool("src", 100.0))];
        for i in 0..5 {
            pool_.push(pool(&format!("p{i}"), rng.below(90) as f64));
        }
        let runs: Vec<Run<u32>> = (0..8)
            .map(|n| {
                let mut r = run(n, Some("src"));
                for i in 0..5 {
                    if rng.below(2) == 0 {
                        r.rejected.insert(id(&format!("p{i}")));
                    }
                }
                r
            })
            .collect();
        let plan = assign(&runs, &pool_, &headroom(), AT);
        assert_eq!(plan, assign(&runs, &pool_, &headroom(), AT));
        let rejected: Vec<usize> = plan
            .steps
            .iter()
            .map(|s| runs.iter().find(|r| r.id == s.run).unwrap().rejected.len())
            .collect();
        assert!(rejected.windows(2).all(|w| w[0] >= w[1]), "{rejected:?}");
        assert_eq!(plan.steps.len(), runs.len());
    }
}
