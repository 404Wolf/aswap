//! Ported from the rule parts of the current binary's keeper tests.
use super::*;
use crate::{
    account::KindId,
    usage::{WEEK_MINUTES, Window},
};

/// A synthetic noon, 2031-03-10T12:00:00Z.
const AT: u64 = 1_930_910_400;
const WINDOW: &str = "fake-weekly";

fn settings(mode: Mode) -> Settings {
    Settings {
        mode,
        window: WINDOW.into(),
    }
}
fn usage(reset: Option<u64>) -> Usage {
    Usage {
        windows: vec![
            Window {
                name: WINDOW.into(),
                used_percent: 0.0,
                resets_at: reset,
                duration_minutes: Some(WEEK_MINUTES),
            },
            Window {
                name: "other-weekly".into(),
                used_percent: 0.0,
                resets_at: Some(0),
                duration_minutes: Some(WEEK_MINUTES),
            },
        ],
        ..Default::default()
    }
}
fn id(label: &str) -> AccountId {
    AccountId::new(label).unwrap()
}
fn identity(key: &str) -> IdentityHash {
    IdentityHash::new(key).unwrap()
}
fn candidate(label: &str, key: &str) -> Candidate {
    Candidate {
        account: Account {
            id: id(label),
            kind: KindId::new("fake").unwrap(),
            label: label.into(),
            identity: Some(identity(key)),
            reserved: false,
        },
        sessions: 0,
        backing_off: false,
        cached: Cached::default(),
    }
}
fn items(plan: Plan) -> Vec<Item> {
    match plan {
        Plan::Check { items } => items,
        other => panic!("not a check: {other:?}"),
    }
}
fn step(items: &[Item], label: &str) -> Step {
    items
        .iter()
        .find(|i| i.account == id(label))
        .unwrap()
        .step
        .clone()
}

#[test]
fn an_unstarted_epoch_or_passed_window_is_not_active() {
    assert_eq!(window_active(&usage(None), WINDOW, AT), Some(false));
    assert_eq!(window_active(&usage(Some(0)), WINDOW, AT), Some(false));
    assert_eq!(window_active(&usage(Some(AT)), WINDOW, AT), Some(false));
    assert_eq!(window_active(&usage(Some(AT + 1)), WINDOW, AT), Some(true));
    assert_eq!(window_active(&Usage::default(), WINDOW, AT), None);
}

#[test]
fn off_or_halted_plans_nothing() {
    let mut ledger = Ledger::default();
    let plan = decide(
        &settings(Mode::Off),
        &mut ledger,
        vec![candidate("a", "k1")],
        AT,
    );
    assert_eq!(plan, Plan::Off);
    assert_eq!(ledger, Ledger::default());
    ledger.halted = true;
    let plan = decide(
        &settings(Mode::On),
        &mut ledger,
        vec![candidate("a", "k1")],
        AT,
    );
    assert_eq!(plan, Plan::Halted);
    assert!(ledger.identities.is_empty());
}

#[test]
fn an_account_without_a_running_window_is_probed_then_sent_to() {
    let mut ledger = Ledger::default();
    let plan = items(decide(
        &settings(Mode::On),
        &mut ledger,
        vec![candidate("a", "k1")],
        AT,
    ));
    assert_eq!(step(&plan, "a"), Step::Probe);
    // The day and time are taken before anything is read or sent.
    let entry = &ledger.identities[&identity("k1")];
    assert_eq!(entry.day, Some(utc_day(AT)));
    assert_eq!(entry.last_at, Some(AT));
    assert_eq!(
        after_probe(&settings(Mode::On), Some(&usage(Some(0))), AT),
        AfterProbe::Send
    );
    let sent = Sent {
        started: true,
        ok: true,
        ..Default::default()
    };
    let after = usage(Some(AT + 7 * 86_400));
    assert_eq!(
        after_send(&settings(Mode::On), sent, Some(Some(&after)), AT),
        SendResult {
            outcome: Outcome::Sent,
            give_up: false
        }
    );
}

#[test]
fn a_running_window_gets_no_prompt() {
    // From the stored reading alone: no read at all.
    let mut cached = candidate("cached", "k1");
    cached.cached.usage = usage(Some(AT + 3600));
    let mut ledger = Ledger::default();
    let plan = items(decide(
        &settings(Mode::On),
        &mut ledger,
        vec![cached, candidate("fresh", "k2")],
        AT,
    ));
    assert_eq!(step(&plan, "cached"), Step::Done(Outcome::WindowActive));
    assert_eq!(step(&plan, "fresh"), Step::Probe);
    // From a fresh read.
    assert_eq!(
        after_probe(&settings(Mode::On), Some(&usage(Some(AT + 60))), AT),
        AfterProbe::Done(Outcome::WindowActive)
    );
    assert_eq!(
        after_probe(&settings(Mode::On), Some(&Usage::default()), AT),
        AfterProbe::Done(Outcome::NoWindow)
    );
    assert_eq!(
        after_probe(&settings(Mode::On), None, AT),
        AfterProbe::Done(Outcome::ProbeFailed)
    );
}

#[test]
fn aliases_of_one_identity_are_checked_once() {
    let mut logged_out = candidate("a-logged-out", "same");
    logged_out.cached.error = Some(ReadError::NeedsLogin);
    let mut nameless = candidate("nameless", "x");
    nameless.account.identity = None;
    let mut ledger = Ledger::default();
    let plan = items(decide(
        &settings(Mode::On),
        &mut ledger,
        vec![logged_out, candidate("b-live", "same"), nameless],
        AT,
    ));
    assert_eq!(step(&plan, "b-live"), Step::Probe);
    assert_eq!(
        step(&plan, "a-logged-out"),
        Step::Skip(Skip::AliasOf {
            account: id("b-live")
        })
    );
    assert_eq!(step(&plan, "nameless"), Step::Skip(Skip::IdentityUnknown));
    assert_eq!(ledger.identities.len(), 1);
}

#[test]
fn one_check_per_identity_per_day_and_twenty_hours_apart() {
    let on = settings(Mode::On);
    let mut ledger = Ledger::default();
    let plan = items(decide(&on, &mut ledger, vec![candidate("a", "k1")], AT));
    assert_eq!(step(&plan, "a"), Step::Probe);
    ledger.record(&identity("k1"), Outcome::SendFailed);
    // Later the same UTC day: nothing, not even a read.
    for later in [AT + 60, AT + 11 * 3600 + 59 * 60] {
        let plan = items(decide(&on, &mut ledger, vec![candidate("a", "k1")], later));
        assert_eq!(step(&plan, "a"), Step::Skip(Skip::CheckedToday));
    }
    // Just past midnight is a new day, but less than 20 h on.
    let midnight = (utc_day(AT) + 1) * crate::time::DAY;
    let plan = items(decide(
        &on,
        &mut ledger,
        vec![candidate("a", "k1")],
        midnight + 60,
    ));
    assert_eq!(step(&plan, "a"), Step::Skip(Skip::TooSoon));
    // The next day, 20 h or more later, checks again.
    let plan = items(decide(
        &on,
        &mut ledger,
        vec![candidate("a", "k1")],
        AT + 86_400,
    ));
    assert_eq!(step(&plan, "a"), Step::Probe);
}

#[test]
fn dry_run_probes_but_never_sends() {
    let mut ledger = Ledger::default();
    let dry = settings(Mode::DryRun);
    let plan = items(decide(&dry, &mut ledger, vec![candidate("a", "k1")], AT));
    assert_eq!(step(&plan, "a"), Step::Probe);
    assert_eq!(
        after_probe(&dry, Some(&usage(Some(0))), AT),
        AfterProbe::Done(Outcome::WouldSend)
    );
}

#[test]
fn busy_backing_off_limited_or_logged_out_accounts_are_left_alone() {
    let mut in_use = candidate("in-use", "k1");
    in_use.sessions = 1;
    let mut alias_busy = candidate("alias-busy", "k6");
    alias_busy.sessions = 2;
    let mut backoff = candidate("backoff", "k2");
    backoff.backing_off = true;
    let mut limited = candidate("limited", "k3");
    limited.cached.error = Some(ReadError::ProviderLimit);
    let mut logged_out = candidate("logged-out", "k4");
    logged_out.cached.error = Some(ReadError::NeedsLogin);
    let mut ledger = Ledger::default();
    let plan = items(decide(
        &settings(Mode::On),
        &mut ledger,
        vec![
            in_use,
            backoff,
            limited,
            logged_out,
            candidate("a-idle", "k6"),
            alias_busy,
        ],
        AT,
    ));
    assert_eq!(step(&plan, "in-use"), Step::Done(Outcome::InUse));
    assert_eq!(step(&plan, "backoff"), Step::Done(Outcome::Backoff));
    assert_eq!(step(&plan, "limited"), Step::Done(Outcome::Limited));
    assert_eq!(step(&plan, "logged-out"), Step::Done(Outcome::NeedsLogin));
    // A busy alias keeps its identity's window running.
    assert_eq!(step(&plan, "a-idle"), Step::Done(Outcome::InUse));
    // All of them are done for today.
    assert!(
        ledger
            .identities
            .values()
            .all(|e| e.day == Some(utc_day(AT)))
    );
}

#[test]
fn send_results_are_classified() {
    let on = settings(Mode::On);
    let started = Sent {
        started: true,
        ..Default::default()
    };
    let window = usage(Some(AT + 86_400));
    let judge = |sent, after| after_send(&on, sent, after, AT).outcome;
    assert_eq!(judge(Sent::default(), None), Outcome::StartFailed);
    assert_eq!(
        judge(
            Sent {
                money: true,
                ok: true,
                ..started
            },
            Some(Some(&window))
        ),
        Outcome::Refused
    );
    assert_eq!(
        judge(
            Sent {
                timed_out: true,
                ..started
            },
            None
        ),
        Outcome::Timeout
    );
    assert_eq!(judge(started, Some(Some(&window))), Outcome::SendFailed);
    // Through, but the read after it failed: unknown until the next check.
    let ok = Sent {
        ok: true,
        ..started
    };
    assert_eq!(
        after_send(&on, ok, Some(None), AT),
        SendResult {
            outcome: Outcome::Unverified,
            give_up: false
        }
    );
}

#[test]
fn a_prompt_that_starts_no_window_gives_up_until_off() {
    let on = settings(Mode::On);
    let ok = Sent {
        started: true,
        ok: true,
        ..Default::default()
    };
    for after in [usage(None), usage(Some(AT)), usage(Some(0))] {
        let result = after_send(&on, ok, Some(Some(&after)), AT);
        assert_eq!(
            result,
            SendResult {
                outcome: Outcome::Sent,
                give_up: true
            }
        );
    }
    let mut ledger = Ledger::default();
    ledger.give_up(&identity("k1"));
    let plan = items(decide(&on, &mut ledger, vec![candidate("a", "k1")], AT));
    assert_eq!(step(&plan, "a"), Step::Done(Outcome::NoWindowAfterSend));
}

#[test]
fn money_halts_the_keeper() {
    let mut ledger = Ledger::default();
    ledger.record(&identity("k1"), Outcome::Refused);
    assert!(ledger.halted);
    let plan = decide(
        &settings(Mode::On),
        &mut ledger,
        vec![candidate("b", "k2")],
        AT + 86_400,
    );
    assert_eq!(plan, Plan::Halted);
}

#[test]
fn outcomes_serialize_as_kebab_case() {
    assert_eq!(
        serde_json::to_value(Outcome::NoWindowAfterSend).unwrap(),
        "no-window-after-send"
    );
    assert_eq!(
        serde_json::to_value(Step::Skip(Skip::CheckedToday)).unwrap(),
        serde_json::json!({"skip": {"skip": "checked-today"}})
    );
}
