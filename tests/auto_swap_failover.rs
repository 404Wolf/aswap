use aswap::{
    provider::Provider,
    store::{Account, Auto},
    usage::{self, Cached, Usage, Window},
};

fn account(label: &str) -> Account {
    Account {
        provider: Provider::Claude,
        label: label.into(),
    }
}

fn fresh_cache(used_percent: f64, at: u64, resets_at: u64) -> Cached {
    Cached {
        usage: Usage {
            windows: vec![Window {
                name: "seven_day".into(),
                used_percent,
                resets_at: Some(resets_at),
                duration_minutes: Some(10_080),
                codex_slot: None,
            }],
            ..Default::default()
        },
        fetched_at: at,
        last_attempt: at,
        next_poll_at: at + 900,
        ..Default::default()
    }
}

#[test]
fn choose_switches_away_from_provider_limited_account_when_not_in_mid_session_retry() {
    let at = 1_800_000_000;
    let resets_at = at + 86_400;
    let settings = Auto {
        enabled: true,
        threshold: 90.0,
        ..Default::default()
    };

    // Active account hit its weekly limit live (mark_limited set error="provider-limit"),
    // even though its last cached reading was only 45%.
    let mut current = fresh_cache(45.0, at - 600, resets_at);
    current.error = Some("provider-limit".into());
    current.last_attempt = at;
    current.next_poll_at = at + 900;

    let backup = fresh_cache(20.0, at - 60, resets_at + 3_600);
    let entries = vec![(account("a"), current), (account("b"), backup)];

    // Even with `limited = false` (monitor tick / new launch), choose() MUST switch away!
    let picked = usage::choose("a", &entries, &settings, at, false, None)
        .expect("expected failover from provider-limit account to healthy backup");
    assert_eq!(picked.label, "b");
}

#[test]
fn choose_switches_away_from_http_401_expired_account() {
    let at = 1_800_000_000;
    let resets_at = at + 86_400;
    let settings = Auto {
        enabled: true,
        threshold: 90.0,
        ..Default::default()
    };

    let mut expired = fresh_cache(10.0, at - 600, resets_at);
    expired.error = Some("http-401".into());
    expired.http_status = Some(401);

    let healthy = fresh_cache(30.0, at - 60, resets_at + 3_600);
    let entries = vec![(account("a"), expired), (account("b"), healthy)];

    let picked = usage::choose("a", &entries, &settings, at, false, None)
        .expect("expected failover from http-401 account to healthy backup");
    assert_eq!(picked.label, "b");
}

#[test]
fn choose_fails_over_to_rate_limited_backup_when_current_is_provider_limited() {
    let at = 1_800_000_000;
    let resets_at = at + 86_400;
    let settings = Auto {
        enabled: true,
        threshold: 90.0,
        ..Default::default()
    };

    let mut current = fresh_cache(40.0, at - 600, resets_at);
    current.error = Some("provider-limit".into());

    // Backup's usage endpoint is rate-limited (HTTP 429), but last known usage is 15%.
    let mut backup = fresh_cache(15.0, at - 1_800, resets_at);
    backup.error = Some("http-429".into());
    backup.http_status = Some(429);

    let entries = vec![(account("a"), current), (account("b"), backup)];
    let picked = usage::choose("a", &entries, &settings, at, false, None)
        .expect("expected failover to rate-limited backup with last-known headroom");
    assert_eq!(picked.label, "b");
}

#[test]
fn provider_limited_account_is_never_selected_as_rate_limited_fallback() {
    let at = 1_800_000_000;
    let resets_at = at + 86_400;
    let settings = Auto {
        enabled: true,
        threshold: 90.0,
        ..Default::default()
    };

    let mut current = fresh_cache(100.0, at - 60, resets_at);
    current.error = Some("provider-limit".into());

    // Another account ALSO hit provider-limit while carrying a prior HTTP 429 status.
    let mut also_limited = fresh_cache(10.0, at - 1_800, resets_at);
    also_limited.error = Some("provider-limit".into());
    also_limited.http_status = Some(429);

    let entries = vec![(account("a"), current), (account("b"), also_limited)];
    assert!(
        usage::choose("a", &entries, &settings, at, true, None).is_none(),
        "provider-limit account must never be selected as a fallback"
    );
}

#[test]
fn adopt_refresh_owner_live_while_profile_is_running() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = aswap::store::Store::open(dir.path().to_path_buf()).unwrap();
    let acct = account("active-claude");
    {
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        state.accounts.push(acct.clone());
        store.save(&state).unwrap();
    }
    // Hold an active profile lease (simulating a running Claude agent session).
    let _lease = store.lease(&acct).unwrap();

    // Adopting a refresh owner from the unconfigured/off state must NOT fail with
    // "stop running profiles before changing refresh ownership".
    // (The subsequent SSH poll to the synthetic host will fail, which is expected;
    // what matters is that coordination.json was written and the ownership gate passed.)
    let res = aswap::coordination::configure(&store, "synthetic-owner");
    if let Err(err) = res {
        assert_ne!(
            err.0, "stop running profiles before changing refresh ownership",
            "live adoption of a refresh owner must not require stopping running profiles"
        );
    }
    let settings = aswap::coordination::settings(&store).unwrap();
    assert_eq!(settings.host.as_deref(), Some("synthetic-owner"));
    assert!(!settings.owner);
}

#[test]
fn choose_switches_away_from_four_day_stale_account_to_fresh_healthy_account() {
    let at = 1_800_000_000;
    let resets_at = at + 86_400;
    let settings = Auto {
        enabled: true,
        threshold: 90.0,
        ..Default::default()
    };

    // Active account has a 4-day-stale cache (e.g. bigbox-2 before sync).
    let four_days = 4 * 86_400;
    let stale_current = fresh_cache(20.0, at - four_days, resets_at);
    assert_eq!(stale_current.health(at), usage::AccountHealth::Stale);

    let fresh_backup = fresh_cache(11.0, at - 60, resets_at + 3_600);
    assert_eq!(fresh_backup.health(at), usage::AccountHealth::Healthy);

    let entries = vec![
        (account("stale"), stale_current),
        (account("fresh"), fresh_backup),
    ];
    let picked = usage::choose("stale", &entries, &settings, at, false, None)
        .expect("expected failover from 4d-stale account to fresh healthy account");
    assert_eq!(picked.label, "fresh");
}
