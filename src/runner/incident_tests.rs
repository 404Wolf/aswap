//! Incident 2026-11-29 (server t7wk stayed on an exhausted agy account):
//! the server's three agy caches as stored (percentages and resets from its
//! metadata; resets_at 0 = agy's epoch for an unstarted bucket). Fakes only.
use super::*;

const AT: u64 = 1_795_928_420;
fn agy(label: &str) -> Account {
    Account {
        provider: Provider::Agy,
        label: label.into(),
    }
}
fn server_entries() -> Vec<(Account, usage::Cached)> {
    let w = |name: &str, used: f64, reset: u64, minutes: u64| serde_json::json!({"name":name,"used_percent":used,"resets_at":reset,"duration_minutes":minutes});
    let cache = |windows: Vec<serde_json::Value>| -> usage::Cached {
        serde_json::from_value(serde_json::json!({
            "fetched_at": AT - 20, "next_poll_at": AT + 160, "last_attempt": AT - 20,
            "usage": {"windows": windows}}))
        .unwrap()
    };
    vec![
        (
            agy("wolf-google-m16737098"),
            cache(vec![
                w("gemini-weekly", 1.77, 1_796_530_155, 10080),
                w("gemini-5h", 5.09, 1_795_943_355, 300),
                w("3p-weekly", 0.0, 0, 10080),
                w("3p-5h", 0.0, 0, 300),
            ]),
        ),
        (
            agy("wolf-google-personal"),
            cache(vec![
                w("gemini-weekly", 27.98, 1_796_498_856, 10080),
                w("gemini-5h", 6.05, 1_795_943_348, 300),
                w("3p-weekly", 0.0, 0, 10080),
                w("3p-5h", 0.0, 0, 300),
            ]),
        ),
        (
            agy("wolf-google-second"),
            cache(vec![
                w("gemini-weekly", 100.0, 1_796_281_307, 10080),
                w("gemini-5h", 23.02, 1_795_931_973, 300),
                w("3p-weekly", 50.0, 1_796_279_714, 10080),
                w("3p-5h", 0.0, 0, 300),
            ]),
        ),
    ]
}
fn settings() -> store::Auto {
    store::Auto {
        enabled: true,
        threshold: 90.0,
        last_switch: AT - 1560,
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
        .filter_cached(&store, "wolf-google-second", server_entries())
}

#[test]
fn every_server_cache_is_a_known_reading() {
    for (account, cache) in server_entries() {
        assert!(cache.used(AT).is_some(), "{}", account.label);
        assert_eq!(cache.reason(AT), usage::Reason::Fresh, "{}", account.label);
    }
}

#[test]
fn the_exhausted_default_is_over_the_threshold_and_left_for_the_healthy_account() {
    let entries = gemini_session();
    let second = &entries
        .iter()
        .find(|(a, _)| a.label == "wolf-google-second")
        .unwrap()
        .1;
    assert_eq!(second.used(AT), Some(100.0));
    let unforced = usage::choose("wolf-google-second", &entries, &settings(), AT, false, None);
    assert_healthy(&entries, unforced);
}
/// A target with known room under the threshold. (prefer = weekly-reset
/// picks personal, whose weekly window resets first; m16737098 qualifies
/// as well.)
fn assert_healthy(entries: &[(Account, usage::Cached)], target: Option<&Account>) {
    let target = target.expect("no target");
    let cache = &entries
        .iter()
        .find(|(a, _)| a.label == target.label)
        .unwrap()
        .1;
    assert_ne!(target.label, "wolf-google-second");
    assert!(cache.used(AT).is_some_and(|u| u < 90.0), "{}", target.label);
}

#[test]
fn live_recovery_from_the_exhausted_default_moves_to_the_healthy_account() {
    for entries in [server_entries(), gemini_session()] {
        let target = recovery_target("wolf-google-second", &entries, &settings(), AT, None);
        assert_healthy(&entries, target);
    }
}
