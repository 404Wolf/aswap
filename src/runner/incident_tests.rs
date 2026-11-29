//! Regression: an --auto agy session stayed on an exhausted account while
//! another had room. Caches shaped as agy 1.5 leaves them (resets_at 0 for
//! an unstarted bucket, as written before the parse fix); synthetic values.
use super::*;

const AT: u64 = 1_800_000_000;
fn agy(label: &str) -> Account {
    Account {
        provider: Provider::Agy,
        label: label.into(),
    }
}
fn stored_entries() -> Vec<(Account, usage::Cached)> {
    let w = |name: &str, used: f64, reset: u64, minutes: u64| serde_json::json!({"name":name,"used_percent":used,"resets_at":reset,"duration_minutes":minutes});
    let cache = |windows: Vec<serde_json::Value>| -> usage::Cached {
        serde_json::from_value(serde_json::json!({
            "fetched_at": AT - 20, "next_poll_at": AT + 160, "last_attempt": AT - 20,
            "usage": {"windows": windows}}))
        .unwrap()
    };
    vec![
        (
            agy("acct-a"),
            cache(vec![
                w("gemini-weekly", 2.0, AT + 600_000, 10080),
                w("gemini-5h", 5.0, AT + 15_000, 300),
                w("3p-weekly", 0.0, 0, 10080),
                w("3p-5h", 0.0, 0, 300),
            ]),
        ),
        (
            agy("acct-b"),
            cache(vec![
                w("gemini-weekly", 30.0, AT + 500_000, 10080),
                w("gemini-5h", 6.0, AT + 15_000, 300),
                w("3p-weekly", 0.0, 0, 10080),
                w("3p-5h", 0.0, 0, 300),
            ]),
        ),
        (
            agy("acct-c"),
            cache(vec![
                w("gemini-weekly", 100.0, AT + 350_000, 10080),
                w("gemini-5h", 20.0, AT + 4_000, 300),
                w("3p-weekly", 50.0, AT + 350_000, 10080),
                w("3p-5h", 0.0, 0, 300),
            ]),
        ),
    ]
}
fn settings() -> store::Auto {
    store::Auto {
        enabled: true,
        threshold: 90.0,
        last_switch: AT - 1_500,
        ..store::Auto::default()
    }
}
/// The entries as a gemini-4-neon-xhigh --auto session judges them.
fn gemini_session() -> Vec<(Account, usage::Cached)> {
    let t = tempfile::tempdir().unwrap();
    let store = Store::open(t.path().join("store")).unwrap();
    let args = ["--model".to_owned(), "gemini-4-neon-xhigh".to_owned()];
    crate::models::Gate::new(Provider::Agy, &args)
        .unwrap()
        .filter_cached(&store, "acct-c", stored_entries())
}

#[test]
fn every_stored_cache_is_a_known_reading() {
    for (account, cache) in stored_entries() {
        assert!(cache.used(AT).is_some(), "{}", account.label);
        assert_eq!(cache.reason(AT), usage::Reason::Fresh, "{}", account.label);
    }
}

#[test]
fn the_exhausted_default_is_over_the_threshold_and_left_for_the_healthy_account() {
    let entries = gemini_session();
    let second = &entries
        .iter()
        .find(|(a, _)| a.label == "acct-c")
        .unwrap()
        .1;
    assert_eq!(second.used(AT), Some(100.0));
    let unforced = usage::choose("acct-c", &entries, &settings(), AT, false, None);
    assert_healthy(&entries, unforced);
}
/// A target with known room under the threshold. (prefer = weekly-reset
/// picks acct-b, whose weekly window resets first; acct-a qualifies too.)
fn assert_healthy(entries: &[(Account, usage::Cached)], target: Option<&Account>) {
    let target = target.expect("no target");
    let cache = &entries
        .iter()
        .find(|(a, _)| a.label == target.label)
        .unwrap()
        .1;
    assert_ne!(target.label, "acct-c");
    assert!(cache.used(AT).is_some_and(|u| u < 90.0), "{}", target.label);
}

#[test]
fn live_recovery_from_the_exhausted_default_moves_to_the_healthy_account() {
    for entries in [stored_entries(), gemini_session()] {
        let target = recovery_target("acct-c", &entries, &settings(), AT, None);
        assert_healthy(&entries, target);
    }
}
