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

#[test]
fn auth_expired_health_covers_all_login_expiry_errors_and_fails_over() {
    let at = 1_800_000_000;
    let resets_at = at + 86_400;
    let settings = Auto {
        enabled: true,
        threshold: 90.0,
        ..Default::default()
    };

    for (error, http_status) in [
        ("http-401", Some(401)),
        ("refresh-http-401", None),
        ("refresh-invalid-grant", Some(400)),
        ("claude-login-expired", None),
        ("agy-refresh-invalid-grant", None),
        ("agy-usage-access-expired", None),
        ("agy-usage-auth-unavailable", None),
    ] {
        // Even with fetched_at == 0 (never fetched), AuthExpired must still fail over!
        let dead = Cached {
            error: Some(error.into()),
            http_status,
            fetched_at: 0,
            ..Default::default()
        };
        assert_eq!(
            dead.health(at),
            usage::AccountHealth::AuthExpired,
            "expected AuthExpired for error={error}"
        );
        assert!(dead.is_exhausted_or_unusable(at));

        // Even when the only backup is at 95% (above soft threshold 90%), an
        // AuthExpired account must fail over to remaining usable quota.
        let backup = fresh_cache(95.0, at - 60, resets_at);
        let entries = vec![(account("dead"), dead), (account("backup"), backup)];
        let picked = usage::choose("dead", &entries, &settings, at, false, Some("dead"))
            .unwrap_or_else(|| {
                panic!("expected failover from {error} even when pinned/over-threshold")
            });
        assert_eq!(picked.label, "backup");
    }
}

#[test]
fn active_needs_failover_detects_expired_local_claude_token_and_http_401() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = aswap::store::Store::open(dir.path().to_path_buf()).unwrap();
    let dead = account("chatgpt3");
    let healthy = account("chatgpt");
    let at = 1_800_000_000;
    let resets_at = at + 86_400;
    {
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        state.accounts.push(dead.clone());
        state.accounts.push(healthy.clone());
        state.active.insert(Provider::Claude, "chatgpt3".into());
        state.auto.insert(
            Provider::Claude,
            Auto {
                enabled: true,
                threshold: 90.0,
                ..Default::default()
            },
        );
        store.save(&state).unwrap();
    }

    let dead_dir = store.profile(Provider::Claude, "chatgpt3").unwrap();
    let healthy_dir = store.profile(Provider::Claude, "chatgpt").unwrap();
    std::fs::create_dir_all(&dead_dir).unwrap();
    std::fs::create_dir_all(&healthy_dir).unwrap();

    // Healthy cache on both: no failover needed.
    aswap::store::json_write(
        &dead_dir.join("usage-cache.json"),
        &fresh_cache(45.0, at - 60, resets_at),
    )
    .unwrap();
    aswap::store::json_write(
        &healthy_dir.join("usage-cache.json"),
        &fresh_cache(0.0, at - 60, resets_at + 3_600),
    )
    .unwrap();
    assert!(!aswap::runner::active_needs_failover(
        &store,
        Provider::Claude,
        at
    ));

    // Case 1: Active account gets http-401 in usage-cache.json -> immediate failover needed.
    let mut c401 = fresh_cache(45.0, at - 60, resets_at);
    c401.error = Some("http-401".into());
    c401.http_status = Some(401);
    aswap::store::json_write(&dead_dir.join("usage-cache.json"), &c401).unwrap();
    assert!(aswap::runner::active_needs_failover(
        &store,
        Provider::Claude,
        at
    ));

    // Case 2: Usage cache looks fresh (no error yet), but local access-only Claude token
    // already expired (expiresAt in the past, no refreshToken, like on a follower).
    aswap::store::json_write(
        &dead_dir.join("usage-cache.json"),
        &fresh_cache(45.0, at - 60, resets_at),
    )
    .unwrap();
    aswap::store::json_write(
        &dead_dir.join(".credentials.json"),
        &serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "synthetic-expired-token",
                "expiresAt": 1_000_000_000_000_u64
            }
        }),
    )
    .unwrap();
    assert!(aswap::runner::active_needs_failover(
        &store,
        Provider::Claude,
        at
    ));
}

#[test]
fn follower_cached_judges_expired_local_claude_token_and_preserves_401_on_sync_failure() {
    let dir = tempfile::TempDir::new().unwrap();
    let data = dir.path().join("data");
    let store = aswap::store::Store::open(data.join("aswap")).unwrap();
    let dead = account("chatgpt3");
    let healthy = account("chatgpt");
    let at = aswap::now();
    let resets_at = at + 86_400;
    {
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        state.accounts.push(dead.clone());
        state.accounts.push(healthy.clone());
        state.active.insert(Provider::Claude, "chatgpt3".into());
        state.auto.insert(
            Provider::Claude,
            Auto {
                enabled: true,
                threshold: 90.0,
                ..Default::default()
            },
        );
        store.save(&state).unwrap();
    }
    // Configure as a follower whose last_sync is fresh (within poll interval)
    // so cached() reads local cache without invoking SSH.
    aswap::store::json_write(
        &store.root.join("coordination.json"),
        &serde_json::json!({
            "owner": false,
            "host": "synthetic-owner",
            "last_sync": at,
            "last_attempt": at,
            "failures": 0,
            "last_issued": at
        }),
    )
    .unwrap();

    let dead_dir = store.profile(Provider::Claude, "chatgpt3").unwrap();
    let healthy_dir = store.profile(Provider::Claude, "chatgpt").unwrap();
    std::fs::create_dir_all(&dead_dir).unwrap();
    std::fs::create_dir_all(&healthy_dir).unwrap();

    // Case 1: Fresh usage cache (45% used, no error yet), but local access-only
    // Claude token is already expired -> follower cached() must judge it AuthExpired
    // and runner::tick must switch default to healthy backup.
    aswap::store::json_write(
        &dead_dir.join("usage-cache.json"),
        &fresh_cache(45.0, at.saturating_sub(60), resets_at),
    )
    .unwrap();
    aswap::store::json_write(
        &healthy_dir.join("usage-cache.json"),
        &fresh_cache(0.0, at.saturating_sub(60), resets_at + 3_600),
    )
    .unwrap();
    aswap::store::json_write(
        &dead_dir.join(".credentials.json"),
        &serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "synthetic-expired-token",
                "expiresAt": 1_000_000_000_000_u64
            }
        }),
    )
    .unwrap();
    aswap::store::json_write(
        &healthy_dir.join(".credentials.json"),
        &serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "synthetic-healthy-token",
                "expiresAt": (at + 3600) * 1000
            }
        }),
    )
    .unwrap();

    let judged = usage::cached(&store, &dead).unwrap();
    assert_eq!(judged.error.as_deref(), Some("claude-login-expired"));
    assert_eq!(judged.health(at), usage::AccountHealth::AuthExpired);

    let switched = aswap::runner::tick(&store, Provider::Claude, false).unwrap();
    assert_eq!(switched.as_deref(), Some("chatgpt"));

    // Case 2: Existing http-401 in cache is preserved even when forced SSH poll
    // fails deterministically (via a stub `ssh` binary in a child process).
    let mut c401 = fresh_cache(45.0, at.saturating_sub(60), resets_at);
    c401.error = Some("http-401".into());
    c401.http_status = Some(401);
    aswap::store::json_write(&dead_dir.join("usage-cache.json"), &c401).unwrap();
    aswap::store::json_write(
        &dead_dir.join(".credentials.json"),
        &serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "synthetic-revoked-token",
                "expiresAt": (at + 3600) * 1000
            }
        }),
    )
    .unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let marker = dir.path().join("ssh-called");
    let ssh = bin.join("ssh");
    std::fs::write(
        &ssh,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_aswap"))
        .args([
            "usage",
            "claude",
            "--account",
            "chatgpt3",
            "--refresh",
            "--json",
        ])
        .env_clear()
        .env("PATH", path)
        .env("HOME", dir.path())
        .env("XDG_DATA_HOME", &data)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        marker.exists(),
        "deterministic stub ssh must have been invoked"
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        value["accounts"][0]["usage_error"]["class"],
        "expired-or-invalid-token"
    );
    assert_eq!(value["accounts"][0]["usage_error"]["http_status"], 401);
}

#[test]
fn mark_auth_expired_for_skips_if_credentials_rotated_and_preserve_auth_expired_keeps_live_401() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = aswap::store::Store::open(dir.path().to_path_buf()).unwrap();
    let acct = account("chatgpt3");
    let at = aswap::now();
    let resets_at = at + 86_400;
    {
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        state.accounts.push(acct.clone());
        store.save(&state).unwrap();
    }
    let profile = store.profile(Provider::Claude, "chatgpt3").unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    aswap::store::json_write(
        &profile.join("usage-cache.json"),
        &fresh_cache(20.0, at.saturating_sub(60), resets_at),
    )
    .unwrap();
    aswap::store::json_write(
        &profile.join(".credentials.json"),
        &serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "synthetic-rotated-fresh-token",
                "expiresAt": (at + 3600) * 1000
            }
        }),
    )
    .unwrap();

    // Passing a stale access-token digest from an older launch view must NOT poison the rotated profile.
    usage::mark_auth_expired_for(&store, &acct, Some(b"stale-old-access-digest")).unwrap();
    let after: Cached = aswap::store::json_read(&profile.join("usage-cache.json")).unwrap();
    assert!(
        after.error.is_none(),
        "rotated credentials must not be stamped 401"
    );

    // preserve_auth_expired keeps a live local 401 across older snapshots AND
    // inconclusive errors (e.g. 429), while a strictly newer success clears it.
    let mut local_401 = fresh_cache(20.0, at - 600, resets_at);
    local_401.error = Some("http-401".into());
    local_401.http_status = Some(401);
    local_401.last_attempt = at;
    local_401.next_poll_at = at + 900;

    let mut older_owner = fresh_cache(20.0, at - 300, resets_at);
    older_owner.preserve_auth_expired(&local_401);
    assert_eq!(older_owner.error.as_deref(), Some("http-401"));
    assert_eq!(older_owner.health(at), usage::AccountHealth::AuthExpired);

    let mut owner_429 = fresh_cache(20.0, at - 300, resets_at);
    owner_429.error = Some("http-429".into());
    owner_429.http_status = Some(429);
    owner_429.preserve_auth_expired(&local_401);
    assert_eq!(owner_429.error.as_deref(), Some("http-401"));
    assert_eq!(owner_429.health(at), usage::AccountHealth::AuthExpired);

    let mut newer_owner = fresh_cache(25.0, at + 10, resets_at);
    newer_owner.preserve_auth_expired(&local_401);
    assert!(newer_owner.error.is_none());

    // Locally expired token overrides an old http-403 into AuthExpired.
    let mut old_403 = fresh_cache(20.0, at - 600, resets_at);
    old_403.error = Some("http-403".into());
    old_403.http_status = Some(403);
    let judged = usage::judged(old_403, usage::Login::Expired, false);
    assert_eq!(judged.error.as_deref(), Some("claude-login-expired"));
    assert_eq!(judged.health(at), usage::AccountHealth::AuthExpired);
}

#[test]
fn cached_access_auth_expired_corroborates_only_active_access_expiry() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = aswap::store::Store::open(dir.path().to_path_buf()).unwrap();
    let at = aswap::now();
    let resets_at = at + 7200;
    let acct = Account {
        provider: Provider::Claude,
        label: "chatgpt1".into(),
    };
    {
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        state.accounts.push(acct.clone());
        store.save(&state).unwrap();
    }
    let profile = store.profile(Provider::Claude, "chatgpt1").unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    aswap::store::json_write(
        &profile.join(".credentials.json"),
        &serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "synthetic-healthy-token",
                "expiresAt": (at + 3600) * 1000
            }
        }),
    )
    .unwrap();
    aswap::store::json_write(
        &profile.join("usage-cache.json"),
        &fresh_cache(20.0, at.saturating_sub(60), resets_at),
    )
    .unwrap();
    let launched =
        usage::access_token_digest(Provider::Claude, &profile.join(".credentials.json")).unwrap();
    assert!(!usage::cached_access_auth_expired(
        &store,
        &acct,
        Some(&launched),
        at
    ));

    // A refresh-token failure alone while the access token is still valid must
    // not corroborate a screen redraw into interrupting live work.
    let mut refresh_fail = fresh_cache(20.0, at.saturating_sub(60), resets_at);
    refresh_fail.error = Some("refresh-invalid-grant".into());
    aswap::store::json_write(&profile.join("usage-cache.json"), &refresh_fail).unwrap();
    assert!(!usage::cached_access_auth_expired(
        &store,
        &acct,
        Some(&launched),
        at
    ));

    // A legacy/digestless http-401 cache entry must NOT corroborate (could be
    // stale across a rotation).
    let mut legacy_401 = fresh_cache(20.0, at.saturating_sub(60), resets_at);
    legacy_401.error = Some("http-401".into());
    legacy_401.http_status = Some(401);
    legacy_401.auth_digest = None;
    aswap::store::json_write(&profile.join("usage-cache.json"), &legacy_401).unwrap();
    assert!(!usage::cached_access_auth_expired(
        &store,
        &acct,
        Some(&launched),
        at
    ));

    // Matching http-401 with matching auth_digest and launch token corroborates.
    usage::mark_auth_expired(&store, &acct).unwrap();
    assert!(usage::cached_access_auth_expired(
        &store,
        &acct,
        Some(&launched),
        at
    ));
    // Missing launch fingerprint never skips launch binding.
    assert!(!usage::cached_access_auth_expired(&store, &acct, None, at));
    // A different launch-view token must NOT be corroborated by the canonical profile's 401.
    assert!(!usage::cached_access_auth_expired(
        &store,
        &acct,
        Some(b"different-launch-view-digest"),
        at
    ));

    // Rotating the access token invalidates both launched_access and auth_digest.
    aswap::store::json_write(
        &profile.join(".credentials.json"),
        &serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "synthetic-rotated-token",
                "expiresAt": (at + 3600) * 1000
            }
        }),
    )
    .unwrap();
    let rotated =
        usage::access_token_digest(Provider::Claude, &profile.join(".credentials.json")).unwrap();
    assert!(!usage::cached_access_auth_expired(
        &store,
        &acct,
        Some(&launched),
        at
    ));
    assert!(!usage::cached_access_auth_expired(
        &store,
        &acct,
        Some(&rotated),
        at
    ));

    // Locally expired access token with no refresh token corroborates when it
    // matches the launched access token.
    aswap::store::json_write(
        &profile.join(".credentials.json"),
        &serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "synthetic-expired-token",
                "expiresAt": (at.saturating_sub(60)) * 1000
            }
        }),
    )
    .unwrap();
    let expired_digest =
        usage::access_token_digest(Provider::Claude, &profile.join(".credentials.json")).unwrap();
    assert!(usage::cached_access_auth_expired(
        &store,
        &acct,
        Some(&expired_digest),
        at
    ));
    assert!(!usage::cached_access_auth_expired(
        &store,
        &acct,
        Some(&rotated),
        at
    ));
}
