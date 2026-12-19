//! Ported from the `decide` tests in crates/aswap/src/reset.rs.
use super::*;
use crate::usage::{CreditStatus, Usage, WEEK_MINUTES, Window};

const AT: u64 = 1_800_000_000;
const DAY: u64 = 86_400;

fn kind() -> KindId {
    KindId::new("fake").unwrap()
}
fn id(label: &str) -> AccountId {
    AccountId::new(label).unwrap()
}
fn account(label: &str) -> Account {
    Account {
        id: id(label),
        kind: kind(),
        label: label.into(),
        identity: None,
        reserved: false,
    }
}
fn credit(id: &str, expires_at: Option<u64>) -> ResetCredit {
    ResetCredit {
        id: id.into(),
        status: CreditStatus::Available,
        expires_at,
        title: Some("Full reset (Weekly + 5 hr)".into()),
        description: Some("Ready to redeem".into()),
    }
}
/// A fresh reading: weekly at `weekly`% resetting in `days`.
fn cache(weekly: f64, days: Option<u64>, credits: Vec<ResetCredit>) -> Cached {
    Cached {
        usage: Usage {
            windows: vec![
                Window {
                    name: "session".into(),
                    used_percent: 12.0,
                    resets_at: Some(AT + 3600),
                    duration_minutes: Some(300),
                },
                Window {
                    name: "weekly".into(),
                    used_percent: weekly,
                    resets_at: days.map(|d| AT + d * DAY),
                    duration_minutes: Some(WEEK_MINUTES),
                },
            ],
            available_resets: Some(credits.len() as u64),
            reset_credits: Some(credits),
            ..Default::default()
        },
        fetched_at: AT,
        ..Default::default()
    }
}
fn on() -> Settings {
    Settings {
        mode: Mode::On,
        session_windows: false,
    }
}
fn exhausted() -> Vec<(Account, Cached)> {
    vec![
        (
            account("three"),
            cache(100.0, Some(3), vec![credit("c3", None)]),
        ),
        (
            account("six"),
            cache(100.0, Some(6), vec![credit("c6", None)]),
        ),
        (
            account("one"),
            cache(100.0, Some(1), vec![credit("c1", None)]),
        ),
    ]
}
fn pick(entries: &[(Account, Cached)]) -> Result<Decision, Hold> {
    decide(&kind(), &on(), entries, &History::default(), AT)
}
fn label(result: Result<Decision, Hold>) -> String {
    result.unwrap().account.to_string()
}

#[test]
fn all_exhausted_resets_the_account_whose_weekly_window_resets_farthest_away() {
    let decision = pick(&exhausted()).unwrap();
    assert_eq!(decision.account, id("six"));
    assert_eq!(decision.credit_id, "c6");
    assert_eq!(decision.resets_at, AT + 6 * DAY);
    assert!(
        decision.reason.contains("all 3 usable fake accounts") && decision.reason.contains("6d0h"),
        "{}",
        decision.reason
    );
    // Entry order does not matter.
    let mut reversed = exhausted();
    reversed.reverse();
    assert_eq!(label(pick(&reversed)), "six");
    // The credit id never reaches serialized output.
    let json = serde_json::to_value(&decision).unwrap();
    assert!(json.get("credit_id").is_none(), "{json}");
}

#[test]
fn any_account_with_weekly_headroom_means_no_reset() {
    for (index, used) in [(0, 99.9), (1, 0.0), (2, 50.0)] {
        let mut entries = exhausted();
        entries[index].1 = cache(used, Some(2), vec![credit("x", None)]);
        assert_eq!(
            pick(&entries),
            Err(Hold::Headroom {
                account: entries[index].0.id.clone()
            })
        );
    }
    // A reserved account, or one whose login is gone, is not pool-usable:
    // its room neither blocks a reset nor gets one.
    let mut entries = exhausted();
    entries[2].1 = cache(10.0, Some(1), vec![]);
    entries[2].0.reserved = true;
    assert!(pick(&entries).is_ok_and(|d| d.account != entries[2].0.id));
    let mut entries = exhausted();
    entries[2].1 = cache(10.0, Some(1), vec![]).failed(ReadError::NeedsLogin);
    assert!(pick(&entries).is_ok_and(|d| d.account != entries[2].0.id));
}

#[test]
fn a_full_session_window_with_weekly_headroom_is_not_out_of_usage_by_default() {
    let mut entries = exhausted();
    entries[0].1.usage.windows[0].used_percent = 100.0;
    entries[0].1.usage.windows[1].used_percent = 70.0;
    assert!(matches!(pick(&entries), Err(Hold::Headroom { .. })));
    let mut session_only = exhausted();
    for (_, c) in &mut session_only {
        c.usage.windows[0].used_percent = 100.0;
        c.usage.windows[1].used_percent = 70.0;
    }
    assert!(matches!(pick(&session_only), Err(Hold::Headroom { .. })));
    // With the opt-in, a used-up 5-hour window counts, and quota comes
    // back when it resets.
    let opted = Settings {
        session_windows: true,
        ..on()
    };
    let usable = guard(&kind(), &entries, &opted, AT).unwrap();
    assert_eq!(usable[0], (0, AT + 3600));
    assert!(decide(&kind(), &opted, &session_only, &History::default(), AT).is_ok());
    // Weekly out beats a near session: 7 days outrank 3.
    let weekly = |d| cache(100.0, Some(d), vec![credit(&format!("w{d}"), None)]);
    let entries = vec![(account("three"), weekly(3)), (account("seven"), weekly(7))];
    assert_eq!(label(pick(&entries)), "seven");
}

#[test]
fn unknown_usage_or_reset_time_means_no_reset() {
    let unknown = |change: &dyn Fn(&mut Cached)| {
        let mut entries = exhausted();
        change(&mut entries[0].1);
        pick(&entries)
    };
    let expected = Err(Hold::UsageUnknown {
        account: id("three"),
    });
    assert_eq!(unknown(&|c| c.fetched_at = AT - 601), expected);
    assert_eq!(unknown(&|c| c.error = Some(ReadError::Timeout)), expected);
    assert_eq!(
        unknown(&|c| c.usage.windows[0].resets_at = Some(AT)),
        expected
    );
    assert_eq!(unknown(&|c| *c = Cached::default()), expected);
    // A used-up weekly window with no reset time: when it comes back is
    // unknown, so it is not counted as out.
    assert!(matches!(
        unknown(&|c| c.usage.windows[1].resets_at = None),
        Err(Hold::Headroom { .. })
    ));
}

#[test]
fn ties_break_by_soonest_credit_expiry_then_label() {
    let entries = vec![
        (
            account("b"),
            cache(100.0, Some(6), vec![credit("b1", Some(AT + 9 * DAY))]),
        ),
        (
            account("a"),
            cache(100.0, Some(6), vec![credit("a1", None)]),
        ),
        (
            account("c"),
            cache(100.0, Some(6), vec![credit("c1", Some(AT + 2 * DAY))]),
        ),
    ];
    assert_eq!(label(pick(&entries)), "c");
    let entries = vec![
        (
            account("b"),
            cache(100.0, Some(6), vec![credit("b1", None)]),
        ),
        (
            account("a"),
            cache(100.0, Some(6), vec![credit("a1", None)]),
        ),
    ];
    assert_eq!(label(pick(&entries)), "a");
    let entries = vec![(
        account("a"),
        cache(
            100.0,
            Some(6),
            vec![
                credit("late", Some(AT + 20 * DAY)),
                credit("soon", Some(AT + DAY)),
            ],
        ),
    )];
    assert_eq!(pick(&entries).unwrap().credit_id, "soon");
}

#[test]
fn no_allowance_means_no_reset() {
    let mut entries = exhausted();
    for (_, c) in &mut entries {
        c.usage.available_resets = Some(0);
    }
    assert_eq!(pick(&entries), Err(Hold::NoCredit));
    // An unknown count, a count without details, or a count the listed
    // credits don't explain is unknown, never "none"; it defers when that
    // account could outrank the best known one.
    let deferred = |change: &dyn Fn(&mut Cached)| {
        let mut entries = exhausted();
        for (_, c) in &mut entries {
            change(c);
        }
        pick(&entries)
    };
    let unknown = Err(Hold::AvailabilityUnknown { account: id("six") });
    assert_eq!(deferred(&|c| c.usage.available_resets = None), unknown);
    assert_eq!(deferred(&|c| c.usage.reset_credits = None), unknown);
    assert_eq!(deferred(&|c| c.usage.reset_credits = Some(vec![])), unknown);
    // Unknown only on a nearer account: the farthest known one goes.
    let mut entries = exhausted();
    entries[0].1.usage.available_resets = None;
    assert_eq!(label(pick(&entries)), "six");
    // Unknown on the farthest: wait for it to be known.
    let mut entries = exhausted();
    entries[1].1.usage.reset_credits = None;
    assert_eq!(pick(&entries), unknown);
    // Redeemed, redeeming, expired and unknown credits are not available.
    let mut entries = exhausted();
    entries.truncate(1);
    let credits = entries[0].1.usage.reset_credits.as_mut().unwrap();
    credits[0].status = CreditStatus::Redeemed;
    credits.push(ResetCredit {
        status: CreditStatus::Redeeming,
        ..credit("r", None)
    });
    credits.push(credit("expired", Some(AT)));
    credits.push(ResetCredit {
        status: CreditStatus::Unknown,
        ..credit("u", None)
    });
    assert_eq!(
        pick(&entries),
        Err(Hold::AvailabilityUnknown {
            account: id("three")
        })
    );
    entries[0].1.usage.available_resets = Some(0);
    assert_eq!(pick(&entries), Err(Hold::NoCredit));
    // The farthest account without a credit falls through to the next.
    let mut entries = exhausted();
    entries[1].1.usage.available_resets = Some(0);
    assert_eq!(label(pick(&entries)), "three");
}

#[test]
fn reserved_and_skipped_accounts_are_not_reset() {
    let mut entries = exhausted();
    entries[1].0.reserved = true;
    assert_eq!(label(pick(&entries)), "three");
    let entries = exhausted();
    let mut history = History::default();
    history.skipped.insert(id("six"), AT + 6 * DAY);
    assert_eq!(
        label(decide(&kind(), &on(), &entries, &history, AT)),
        "three"
    );
    // A skip that has run out no longer holds.
    history.skipped.insert(id("six"), AT);
    assert_eq!(label(decide(&kind(), &on(), &entries, &history, AT)), "six");
}

#[test]
fn off_other_kinds_halted_cooldown_and_open_redemptions_never_decide() {
    let entries = exhausted();
    let none = History::default();
    let settings = |mode| Settings {
        mode,
        session_windows: false,
    };
    assert_eq!(
        decide(&kind(), &settings(Mode::Off), &entries, &none, AT),
        Err(Hold::Off)
    );
    assert!(decide(&kind(), &settings(Mode::DryRun), &entries, &none, AT).is_ok());
    // Another kind's accounts never count.
    let other = KindId::new("other").unwrap();
    assert_eq!(
        decide(&other, &on(), &entries, &none, AT),
        Err(Hold::NoAccounts)
    );
    let halted = History {
        halted: true,
        ..Default::default()
    };
    assert_eq!(
        decide(&kind(), &on(), &entries, &halted, AT),
        Err(Hold::Halted)
    );
    let mut recent = History {
        last_spend: Some(AT - 10),
        ..Default::default()
    };
    assert_eq!(
        decide(&kind(), &on(), &entries, &recent, AT),
        Err(Hold::Cooldown {
            until: AT - 10 + COOLDOWN
        })
    );
    // The cooldown ends exactly one hour after the attempt.
    recent.last_spend = Some(AT - COOLDOWN);
    assert!(decide(&kind(), &on(), &entries, &recent, AT).is_ok());
    let verifying = History {
        verifying: Some(id("one")),
        ..Default::default()
    };
    assert_eq!(
        decide(&kind(), &on(), &entries, &verifying, AT),
        Err(Hold::Verifying { account: id("one") })
    );
    let unresolved = History {
        unresolved: Some(id("one")),
        ..Default::default()
    };
    assert_eq!(
        decide(&kind(), &on(), &entries, &unresolved, AT),
        Err(Hold::Unresolved { account: id("one") })
    );
}

#[test]
fn money_wording_refuses_and_plain_reset_wording_passes() {
    for text in [
        "Buy more usage",
        "Purchase a reset",
        "Uses 5 credits",
        "Add credits to continue",
        "add-credits",
        "Upgrade to Pro",
        "Billing: $5",
        "Extra usage",
        "Pay to reset",
        "Charged to your card",
        "Subscribe for more",
        "€4",
        "Bought more",
        "Bought with your plan",
        "Invoicing",
        "See your invoice",
        "Pricing",
    ] {
        assert!(mentions_money(text), "{text}");
    }
    for text in [
        "Full reset (Weekly + 5 hr)",
        "Ready to redeem",
        "Reset your current usage limits",
        "Expires 3 Dec 2026",
    ] {
        assert!(!mentions_money(text), "{text}");
    }
    let mut entries = exhausted();
    entries[0].1.usage.reset_credits.as_mut().unwrap()[0].description =
        Some("Purchase more usage".into());
    assert_eq!(
        pick(&entries),
        Err(Hold::Money {
            account: id("three")
        })
    );
    let mut entries = exhausted();
    entries[2].1.usage.reset_credits.as_mut().unwrap()[0].title = Some("Upgrade for resets".into());
    assert!(matches!(pick(&entries), Err(Hold::Money { .. })));
}

#[test]
fn holds_serialize_with_their_reason() {
    let hold = Hold::Cooldown { until: 5 };
    assert_eq!(
        serde_json::to_value(&hold).unwrap(),
        serde_json::json!({"reason": "cooldown", "until": 5})
    );
    assert_eq!(serde_json::to_value(Mode::DryRun).unwrap(), "dry-run");
}
