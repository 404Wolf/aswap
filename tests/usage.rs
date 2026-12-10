use aswap::{
    provider::Provider,
    store::{Account, Auto, Prefer, Store},
    usage::{self, Cached, Usage, Window},
};

#[test]
fn agy_usage_refresh_uses_the_configured_native_program() {
    use serde_json::{Value, json};
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let account = Account {
        provider: Provider::Agy,
        label: "synthetic".into(),
    };
    let store = Store::open(root.join("agy-store")).unwrap();
    let mut state = store.load().unwrap();
    state.accounts.push(account.clone());
    store.save(&state).unwrap();
    let profile = store.profile(Provider::Agy, &account.label).unwrap();
    aswap::store::json_write(
        &profile.join(Provider::Agy.auth_file()),
        &json!({
            "auth_method":"consumer",
            "id_token_email":"fake@example.com",
            "token":{"access_token":"synthetic-access",
                "refresh_token":"synthetic-refresh","expiry":"2099-01-01T00:00:00Z"}
        }),
    )
    .unwrap();

    let program = root.join("synthetic-agy");
    let path = std::env::var_os("PATH").unwrap();
    let shell = std::env::split_paths(&path)
        .map(|dir| dir.join("sh"))
        .find(|path| path.is_file())
        .unwrap();
    let response = json!({
        "status":"SUCCESS", "conversation_id":"", "num_turns":0,
        "command":{"name":"usage","data":{"groups":[{"buckets":[
            {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.75,
                "reset_time":"2099-01-01T00:00:00Z"}
        ]}]}}
    });
    fs::write(
        &program,
        format!(
            "#!{}\nset -eu\nshift\ncase \"$*\" in\n--version) echo 1.5.13;;\n'-p /usage --output-format json') printf '%s\\n' '{response}';;\n*) exit 1;;\nesac\n",
            shell.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();

    let config = root.join("config");
    fs::create_dir_all(config.join("aswap")).unwrap();
    fs::write(
        config.join("aswap/config.toml"),
        format!(
            "[stores.agy]\nroot = {:?}\nprivate_root = {:?}\nprogram = {program:?}\n",
            store.root,
            root.join("agy-private"),
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_aswap"))
        .args([
            "usage",
            "agy",
            "--account",
            "synthetic",
            "--refresh",
            "--json",
        ])
        .env_clear()
        .env("PATH", path)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", config)
        .env("XDG_DATA_HOME", root.join("legacy-data"))
        .env("ASWAP_AGY_BIN", root.join("missing-agy"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    let bucket = &status["accounts"][0]["usage"]["windows"][0];
    assert_eq!(bucket["name"], "gemini-weekly", "{status}");
    assert_eq!(bucket["used_percent"], 25.0);
    assert_eq!(bucket["duration_minutes"], 10080);
}

fn account(name: &str) -> Account {
    Account {
        provider: Provider::Claude,
        label: name.into(),
    }
}
fn observation(p: f64, at: u64) -> Cached {
    Cached {
        usage: Usage {
            windows: vec![Window {
                name: "five_hour".into(),
                used_percent: p,
                resets_at: None,
                duration_minutes: Some(300),
                codex_slot: None,
            }],
            ..Default::default()
        },
        fetched_at: at,
        next_poll_at: at + 180,
        ..Default::default()
    }
}

#[test]
fn reserved_accounts_are_excluded_from_quota_and_launch_preference_unless_pinned() {
    let at = 1000;
    let mut settings = Auto {
        reserved: vec!["held".into()],
        ..Default::default()
    };
    let mut entries = [
        (account("current"), weekly(100.0, Some(9000), at)),
        (account("held"), weekly(1.0, Some(2000), at)),
        (account("other"), weekly(95.0, Some(5000), at)),
    ];
    for prefer in [Prefer::Headroom, Prefer::WeeklyReset] {
        settings.prefer = prefer;
        assert_eq!(
            usage::choose("current", &entries, &settings, at, true, None).map(|a| a.label.as_str()),
            Some("other")
        );
        assert_eq!(
            usage::choose("current", &entries, &settings, at, true, Some("held"))
                .map(|a| a.label.as_str()),
            Some("held")
        );
    }
    entries[0].1 = weekly(20.0, Some(9000), at);
    assert!(usage::prefer_at_launch("current", &entries, &settings, at).is_none());
    settings.reserved.clear();
    assert_eq!(
        usage::prefer_at_launch("current", &entries, &settings, at).map(|a| a.label.as_str()),
        Some("held")
    );
}
#[test]
fn cache_serializes_fetches_and_backoff_survives_processes() {
    let t = tempfile::tempdir().unwrap();
    let store = Store::open(t.path().join("store")).unwrap();
    let a = account("one");
    {
        let _guard = store.lock().unwrap();
        let mut s = store.load().unwrap();
        s.accounts.push(a.clone());
        store.save(&s).unwrap();
    }
    let c = usage::cached_with(&store, &a, 1000, |_| Ok(observation(42.0, 1000).usage)).unwrap();
    assert_eq!(c.used(1000), Some(42.0));
    usage::cached_with(&store, &a, 1179, |_| panic!("cache bypassed")).unwrap();
    // The old 180-second cadence also stays inside the new polling interval.
    usage::cached_with(&store, &a, 1180, |_| panic!("floor bypassed")).unwrap();
    let c = usage::cached_with(&store, &a, 1900, |_| {
        Err(usage::Failure {
            status: Some(429),
            kind: "http-429",
            retry_after: 3600,
        })
    })
    .unwrap();
    assert!(c.next_poll_at >= 5500);
    assert_eq!(c.used(1900), None);
    usage::cached_with(&store, &a, 2000, |_| panic!("backoff bypassed")).unwrap();
    let c = usage::cached_with(&store, &a, 5600, |_| Ok(observation(10.0, 5600).usage)).unwrap();
    assert_eq!(c.used(5600), Some(10.0));
}
#[test]
fn normalized_provider_usage_and_unknown_values() {
    let u = usage::parse_claude(
        &serde_json::json!({"five_hour":{"utilization":95},"seven_day":{"utilization":20}}),
    )
    .unwrap();
    assert_eq!(u.used(1), Some(95.0));
    assert!(usage::parse_claude(&serde_json::json!({"five_hour":{"utilization":-1}})).is_err());
    let u = usage::parse_codex(&serde_json::json!({"rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":33,"resetsAt":2000,"windowDurationMins":300},"secondary":{"usedPercent":50}}}})).unwrap();
    assert_eq!(u.used(1000), Some(50.0));
    assert_eq!(u.used(2000), None);
    assert_eq!(
        usage::parse_codex(&serde_json::json!({"rateLimits":null}))
            .unwrap()
            .used(1),
        None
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
        usage::choose("a", &entries, &Auto::default(), 1000, false, None)
            .unwrap()
            .label,
        "c"
    );
    assert!(
        usage::choose(
            "a",
            &entries,
            &Auto {
                prefer: Prefer::Headroom,
                last_switch: 900,
                ..Default::default()
            },
            1000,
            false,
            None
        )
        .is_none()
    );
    assert!(usage::choose("a", &entries, &Auto::default(), 1700, false, None).is_none());
    assert!(usage::choose("b", &entries, &Auto::default(), 1000, false, None).is_none());
    assert_eq!(
        usage::choose(
            "b",
            &entries,
            &Auto {
                prefer: Prefer::Headroom,
                last_switch: 900,
                ..Default::default()
            },
            1000,
            true,
            None
        )
        .unwrap()
        .label,
        "c"
    );
}

fn weekly(p: f64, reset: Option<u64>, at: u64) -> Cached {
    let mut c = observation(p, at);
    c.usage.windows.push(Window {
        name: "seven_day".into(),
        used_percent: p,
        resets_at: reset,
        duration_minutes: Some(10080),
        codex_slot: None,
    });
    c
}

#[test]
fn partial_provider_success_preserves_each_unverified_hard_limit() {
    use serde_json::json;

    let reset = chrono::DateTime::from_timestamp(1200, 0)
        .unwrap()
        .to_rfc3339();
    let cases = [
        (
            usage::parse_claude(&json!({
                "five_hour":{"utilization":100},
                "seven_day":{"utilization":100,"resets_at":reset},
                "seven_day_opus":{"utilization":100}
            })),
            usage::parse_claude(&json!({"five_hour":{"utilization":39},"seven_day":null})),
            usage::parse_claude(&json!({"five_hour":{"utilization":39}})),
            usage::parse_claude(&json!({
                "five_hour":{"utilization":39}, "seven_day":{"utilization":80},
                "seven_day_opus":{"utilization":50}
            })),
        ),
        (
            usage::parse_codex(&json!({"rateLimits":{
                "primary":{"usedPercent":100,"windowDurationMins":300},
                "secondary":{"usedPercent":100,"resetsAt":1200,"windowDurationMins":10080}
            }})),
            usage::parse_codex(&json!({"rateLimits":{
                "primary":{"usedPercent":39,"windowDurationMins":300},"secondary":null
            }})),
            usage::parse_codex(&json!({"rateLimits":{
                "primary":{"usedPercent":39,"windowDurationMins":300}
            }})),
            usage::parse_codex(&json!({"rateLimits":{
                "primary":{"usedPercent":80,"windowDurationMins":10080},
                "secondary":{"usedPercent":39,"windowDurationMins":300}
            }})),
        ),
    ];
    for (full, partial, omitted, usable) in cases {
        let old = usage::updated(Cached::default(), Ok(full.unwrap()), 1000);
        // Persist and reload the first partial response before polling again.
        let partial = usage::updated(old, Ok(partial.unwrap()), 1100);
        assert_eq!(partial.used(1100), None);
        assert_eq!(partial.usage.windows.len(), 1);
        assert_eq!(partial.reset_times().min(), Some(1200));
        let partial = serde_json::from_value(serde_json::to_value(partial).unwrap()).unwrap();
        let still_missing = usage::updated(partial, Ok(omitted.unwrap()), 1200);
        assert_eq!(still_missing.used(1200), None);
        let entries = [
            (account("current"), still_missing.clone()),
            (account("verified"), observation(95.0, 1200)),
        ];
        assert_eq!(
            usage::choose(
                "current",
                &entries,
                &Auto {
                    prefer: Prefer::Headroom,
                    last_switch: 1200,
                    ..Default::default()
                },
                1200,
                false,
                None
            )
            .map(|a| a.label.as_str()),
            Some("verified")
        );

        let failed = usage::updated(still_missing, Err(usage::Failure::new("network")), 1210);
        assert_eq!(failed.used(1210), None);
        let usable = usage::updated(failed, Ok(usable.unwrap()), 1250);
        assert_eq!(usable.used(1250), Some(80.0));
    }
}

#[test]
fn a_codex_slot_verifies_its_own_anonymous_limit_even_after_gaining_a_duration() {
    use serde_json::json;

    let read_slot = |slot: &str, duration: Option<u64>, used: f64, reset: u64| {
        let mut response = json!({"rateLimits":{}});
        response["rateLimits"][slot] = json!({
            "usedPercent":used, "resetsAt":reset, "windowDurationMins":duration
        });
        usage::parse_codex(&response)
    };
    for (slot, other) in [("primary", "secondary"), ("secondary", "primary")] {
        let limited = read_slot(slot, None, 100.0, 1100).unwrap();
        let old = usage::updated(Cached::default(), Ok(limited), 1000);
        for duration in [None, Some(10080)] {
            let cross_slot = read_slot(other, duration, 8.0, 2000).unwrap();
            let partial = usage::updated(old.clone(), Ok(cross_slot), 1200);
            assert_eq!(partial.used(1200), None, "{other} cannot verify {slot}");

            let matching = read_slot(slot, duration, 7.0, 2000).unwrap();
            let cache = usage::updated(partial, Ok(matching), 1300);
            let cache: Cached =
                serde_json::from_value(serde_json::to_value(cache).unwrap()).unwrap();
            assert_eq!(cache.used(1300), Some(7.0), "{slot} verifies its limit");
        }
    }
}

fn flat_limit_cache() -> serde_json::Value {
    serde_json::json!({
        "usage":{"windows":[{"name":"five_hour","used_percent":39.0,
            "resets_at":3000,"duration_minutes":300}]},
        "fetched_at":1100,"last_attempt":1100,"next_poll_at":1280,
        "unverified_limits":[{"name":"seven_day","used_percent":100.0,
            "resets_at":1200,"duration_minutes":10080}]
    })
}

#[test]
fn flat_retained_limits_decode_and_keep_the_cache_timestamp_when_migrated() {
    let old: Cached = serde_json::from_value(flat_limit_cache()).unwrap();
    assert_eq!(old.used(1100), None);
    assert_eq!(old.reset_times().min(), Some(1200));
    let stale = weekly(40.0, Some(2000), 1099).usage;
    let cache = usage::updated(old, Ok(stale.clone()), 1099);
    assert_eq!(cache.used(1100), None);
    let encoded = serde_json::to_value(&cache).unwrap();
    assert_eq!(encoded["unverified_limits"][0]["observed_at"], 1100);
    let migrated = serde_json::from_value(encoded).unwrap();
    assert_eq!(usage::updated(migrated, Ok(stale), 1099).used(1100), None);
}

#[test]
fn forced_poll_can_repair_earlier_and_undecodable_cache_formats() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path().join("store")).unwrap();
    // Codex: a Claude login's forced reads keep its usage floor.
    let account = Account {
        provider: Provider::Codex,
        label: "synthetic".into(),
    };
    let mut state = store.load().unwrap();
    state.accounts.push(account.clone());
    store.save(&state).unwrap();
    let profile = store.profile(account.provider, &account.label).unwrap();
    let path = profile.join("usage-cache.json");
    let flat = serde_json::to_vec(&flat_limit_cache()).unwrap();
    let oversized = vec![b' '; 4 * 1024 * 1024 + 1];
    for bytes in [
        flat.as_slice(),
        br#"{"truncated":"#,
        br#"{"usage":42}"#,
        oversized.as_slice(),
    ] {
        aswap::store::atomic(&path, bytes).unwrap();
        let cache = usage::cached_mode_with(&store, &account, 1200, true, |p| {
            assert_eq!(p, profile);
            usage::credentials_changed(&store, &account).unwrap();
            Ok(weekly(39.0, Some(2400), 1200).usage)
        })
        .unwrap();
        assert_eq!(cache.used(1200), Some(39.0));
        let repaired: Cached = aswap::store::json_read(&path).unwrap();
        assert_eq!(repaired.used(1200), Some(39.0));
    }
    aswap::store::atomic(&path, &flat).unwrap();
    let partial = usage::cached_mode_with(&store, &account, 1200, true, |_| {
        Ok(observation(39.0, 1200).usage)
    })
    .unwrap();
    assert_eq!(partial.used(1200), None);
    let persisted: Cached = aswap::store::json_read(&path).unwrap();
    assert_eq!(persisted.used(1200), None);
}

#[test]
fn replaying_an_older_observation_cannot_clear_a_newer_hard_limit() {
    let limited = weekly(100.0, Some(2000), 1200);
    let old_reading = weekly(40.0, Some(2000), 1100).usage;
    let replayed = usage::updated(limited, Ok(old_reading.clone()), 1100);
    assert_eq!(replayed.used(1200), None);
    let replayed_again = usage::updated(replayed, Ok(old_reading.clone()), 1100);
    assert_eq!(replayed_again.used(1200), None);
    let newer = usage::updated(replayed_again, Ok(old_reading), 1201);
    assert_eq!(newer.used(1201), Some(40.0));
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
        assert_eq!(
            usage::choose(
                "full",
                &entries,
                &Auto {
                    prefer: Prefer::WeeklyReset,
                    last_switch: 999,
                    ..Default::default()
                },
                1000,
                limited,
                None
            )
            .unwrap()
            .label,
            "room"
        );
        assert_eq!(
            usage::choose(
                "full",
                &entries,
                &Auto {
                    prefer: Prefer::Headroom,
                    last_switch: 999,
                    ..Default::default()
                },
                1000,
                limited,
                None
            )
            .unwrap()
            .label,
            "room"
        );
    }
    // Soft-threshold crossing alone must not churn accounts above it.
    assert!(usage::choose("soon", &entries, &Auto::default(), 1000, false, None).is_none());
    // Unknown, stale, failed and exhausted observations are never fallback targets.
    let mut unavailable = entries.clone();
    unavailable[1].1.error = Some("provider-limit".into());
    unavailable[2].1.fetched_at = 1;
    assert!(usage::choose("full", &unavailable, &Auto::default(), 1000, true, None).is_none());
    let mut preferred = entries;
    preferred.push((account("below"), weekly(80.0, Some(8000), 1000)));
    assert_eq!(
        usage::choose(
            "full",
            &preferred,
            &Auto {
                prefer: Prefer::WeeklyReset,
                ..Default::default()
            },
            1000,
            true,
            None
        )
        .unwrap()
        .label,
        "below"
    );
}

#[test]
fn last_resort_uses_headroom_even_when_weekly_reset_is_preferred() {
    let mut full = weekly(100.0, Some(9000), 1000);
    full.error = Some("provider-limit".into());
    let entries = vec![
        (account("full"), full),
        (account("soon"), weekly(97.0, Some(2000), 1000)),
        (account("room"), weekly(90.0, Some(5000), 1000)),
    ];
    assert_eq!(
        usage::choose(
            "full",
            &entries,
            &Auto {
                prefer: Prefer::WeeklyReset,
                last_switch: 999,
                ..Default::default()
            },
            1000,
            true,
            None
        )
        .map(|a| a.label.as_str()),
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
    // Forced switch: headroom picks the emptiest; weekly-reset the soonest reset.
    let pick = |prefer| {
        usage::choose(
            "a",
            full,
            &Auto {
                prefer,
                ..Default::default()
            },
            1000,
            false,
            None,
        )
        .unwrap()
        .label
        .clone()
    };
    assert_eq!(pick(Prefer::Headroom), "d");
    assert_eq!(pick(Prefer::WeeklyReset), "c");
    // Over the threshold stays ineligible even when it resets soonest.
    let over = vec![
        (account("a"), weekly(95.0, Some(9000), 1000)),
        (account("b"), weekly(92.0, Some(2000), 1000)),
        (account("c"), weekly(40.0, Some(5000), 1000)),
    ];
    assert_eq!(
        usage::choose(
            "a",
            &over,
            &Auto {
                prefer: Prefer::WeeklyReset,
                ..Default::default()
            },
            1000,
            false,
            None
        )
        .unwrap()
        .label,
        "c"
    );
    // Launch preference: never under headroom; moves only to a strictly sooner reset.
    let headroom = Auto {
        prefer: Prefer::Headroom,
        ..Default::default()
    };
    assert!(usage::prefer_at_launch("b", &entries, &headroom, 1000).is_none());
    assert_eq!(
        usage::prefer_at_launch(
            "b",
            &entries,
            &Auto {
                prefer: Prefer::WeeklyReset,
                ..Default::default()
            },
            1000
        )
        .unwrap()
        .label,
        "e"
    );
    assert!(
        usage::prefer_at_launch(
            "e",
            &entries,
            &Auto {
                prefer: Prefer::WeeklyReset,
                ..Default::default()
            },
            1000
        )
        .is_none()
    );
    assert_eq!(
        usage::prefer_at_launch(
            "d",
            &entries,
            &Auto {
                prefer: Prefer::WeeklyReset,
                ..Default::default()
            },
            1000
        )
        .unwrap()
        .label,
        "e"
    );
    // A passed reset makes the observation stale, so it is no candidate.
    assert_eq!(
        usage::prefer_at_launch(
            "b",
            &entries,
            &Auto {
                prefer: Prefer::WeeklyReset,
                ..Default::default()
            },
            2500
        )
        .map(|a| a.label.as_str()),
        None
    );
}

#[test]
fn concurrent_collectors_share_one_fetch() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("store");
    let store = Store::open(root.clone()).unwrap();
    let a = account("shared");
    {
        let _guard = store.lock().unwrap();
        let mut state = store.load().unwrap();
        state.accounts.push(a.clone());
        store.save(&state).unwrap();
    }
    let count = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let root = &root;
            let count = &count;
            let a = &a;
            scope.spawn(move || {
                let store = Store::open(root.clone()).unwrap();
                usage::cached_with(&store, a, 1000, |_| {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(observation(20.0, 1000).usage)
                })
                .unwrap();
            });
        }
    });
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
}
#[test]
fn app_server_handshake_and_redaction() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let bin = t.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let fake = bin.join("codex");
    std::fs::write(&fake, r##"#!/bin/sh
set -eu
[ "$1" = '-c' ]
shift 2
[ "$1" = 'app-server' ]
IFS= read -r initialize
case "$initialize" in *'"initialize"'*) ;; *) exit 4;; esac
printf '%s\n' '{"id":1,"result":{}}'
IFS= read -r initialized
case "$initialized" in *'"initialized"'*) ;; *) exit 5;; esac
IFS= read -r limits
case "$limits" in *'account/rateLimits/read'*) ;; *) exit 6;; esac
if [ -f "$HOME/fail" ]; then
  printf '%s\n' '{"id":2,"error":{"message":"synthetic-private-error","data":{"http_status":401}}}'
else
  case "$CODEX_HOME" in */other) used=73 ;; *) used=27 ;; esac
  printf '%s\n' '{"method":"noise","params":{}}'
  printf '{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":%s,"windowDurationMins":300}}}}\n' "$used"
fi
"##).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "rpc_child", "--nocapture"])
        .env_clear()
        .env("PATH", path)
        .env("HOME", t.path())
        .env("CODEX_HOME", t.path().join("codex"))
        .env("CLAUDE_CONFIG_DIR", t.path().join("claude"))
        .env("XDG_DATA_HOME", t.path().join("data"))
        .env("ASWAP_RPC_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("synthetic-private-error"));
}
#[test]
fn rpc_child() {
    if std::env::var("ASWAP_RPC_CHILD").as_deref() != Ok("1") {
        return;
    }
    let profile = Provider::Codex.current_home().unwrap();
    let v = usage::codex_rpc(&profile).unwrap();
    assert_eq!(usage::parse_codex(&v).unwrap().used(1), Some(27.0));
    let other = profile.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let v = usage::codex_rpc(&other).unwrap();
    assert_eq!(usage::parse_codex(&v).unwrap().used(1), Some(73.0));
    std::fs::write(
        std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join("fail"),
        b"synthetic",
    )
    .unwrap();
    let err = usage::codex_rpc(&profile).unwrap_err();
    assert!(!format!("{err:?} {err}").contains("synthetic-private-error"));
    aswap::store::json_write(
        &profile.join("auth.json"),
        &serde_json::json!({"tokens":{"access_token":"synthetic-access"}}),
    )
    .unwrap();
    let failure = usage::fetch(
        &Account {
            provider: Provider::Codex,
            label: "synthetic".into(),
        },
        &profile,
    )
    .unwrap_err();
    assert_eq!(failure.status, Some(401));
    assert_eq!(failure.kind, "http-401");
    assert!(!format!("{failure:?}").contains("synthetic-private-error"));
}

#[test]
fn percentages_are_percentage_points_and_windows_remain_separate() {
    for p in [0.0, 0.25, 1.0, 99.0, 100.0] {
        let u = usage::parse_claude(&serde_json::json!({"five_hour":{"utilization":p}, "seven_day":{"utilization":99},"seven_day_opus":{"utilization":12.5}})).unwrap();
        assert_eq!(u.windows[0].used_percent, p);
        assert_eq!(u.windows[1].used_percent, 99.0);
        assert_eq!(u.windows[2].used_percent, 12.5);
        let u =
            usage::parse_codex(&serde_json::json!({"rateLimits":{"primary":{"usedPercent":p}}}))
                .unwrap();
        assert_eq!(u.windows[0].used_percent, p);
    }
    for bad in [
        serde_json::json!(-1),
        serde_json::json!(100.01),
        serde_json::json!("99"),
        serde_json::Value::Null,
    ] {
        assert!(
            usage::parse_claude(&serde_json::json!({"five_hour":{"utilization":bad}})).is_err()
        );
        assert!(
            usage::parse_codex(&serde_json::json!({"rateLimits":{"primary":{"usedPercent":bad}}}))
                .is_err()
        );
    }
}

#[test]
fn expired_windows_refetch_once_then_respect_failure_backoff_and_manual_refresh() {
    let t = tempfile::tempdir().unwrap();
    let store = Store::open(t.path().join("store")).unwrap();
    // Codex: a forced read of a Claude login never cuts its Retry-After
    // short (claude_usage_is_polled_at_most_once_per_floor_per_login).
    let a = Account {
        provider: Provider::Codex,
        label: "one".into(),
    };
    let mut state = store.load().unwrap();
    state.accounts.push(a.clone());
    store.save(&state).unwrap();
    let mut old = observation(70.0, 1000);
    old.next_poll_at = 9000;
    old.usage.windows[0].resets_at = Some(1100);
    aswap::store::json_write(
        &store
            .profile(a.provider, &a.label)
            .unwrap()
            .join("usage-cache.json"),
        &old,
    )
    .unwrap();
    let c = usage::cached_mode_with(&store, &a, 1101, false, |_| {
        Err(usage::Failure::http(429, 2000))
    })
    .unwrap();
    assert_eq!(c.last_attempt, 1101);
    assert!(c.next_poll_at >= 3101);
    assert_eq!(c.http_status, Some(429));
    usage::cached_mode_with(&store, &a, 1102, false, |_| {
        panic!("reset must not bypass Retry-After repeatedly")
    })
    .unwrap();
    let c = usage::cached_mode_with(&store, &a, 1103, true, |_| Ok(observation(5.0, 1103).usage))
        .unwrap();
    assert_eq!(c.used(1103), Some(5.0));
    assert!(c.diagnostic().is_none());
}
#[test]
fn errors_are_safe_and_backoff_caps_without_truncating_retry_after() {
    let mut cache = Cached::default();
    for n in 0..20 {
        cache = usage::updated(cache, Err(usage::Failure::http(401, 0)), 1000 + n);
        assert!(cache.next_poll_at <= 1000 + n + 900);
        assert_eq!(
            cache.diagnostic().unwrap()["class"],
            "expired-or-invalid-token"
        );
    }
    let c = usage::updated(cache, Err(usage::Failure::http(429, 7200)), 2000);
    assert_eq!(c.next_poll_at, 9200);
    assert_eq!(c.diagnostic().unwrap()["retry_after_seconds"], 7200);
    assert_eq!(usage::parse_retry_after(Some("120"), 1000), 120);
    assert_eq!(
        usage::parse_retry_after(Some("Thu, 01 Jan 1970 00:20:00 GMT"), 1000),
        200
    );
    let c = Cached {
        error: Some("synthetic-private-error-material".into()),
        ..Default::default()
    };
    assert!(
        !c.diagnostic()
            .unwrap()
            .to_string()
            .contains("synthetic-private")
    );
}
#[test]
fn legacy_unexplained_hour_long_backoff_is_not_preserved() {
    let t = tempfile::tempdir().unwrap();
    let store = Store::open(t.path().join("store")).unwrap();
    let a = account("one");
    let mut state = store.load().unwrap();
    state.accounts.push(a.clone());
    store.save(&state).unwrap();
    let old = Cached {
        next_poll_at: 99000,
        error: Some("usage-unavailable".into()),
        fetched_at: 1000,
        ..Default::default()
    };
    aswap::store::json_write(
        &store
            .profile(a.provider, &a.label)
            .unwrap()
            .join("usage-cache.json"),
        &old,
    )
    .unwrap();
    let c = usage::cached_mode_with(
        &store,
        &a,
        2000,
        false,
        |_| Ok(observation(8.0, 2000).usage),
    )
    .unwrap();
    assert_eq!(c.used(2000), Some(8.0));
}

#[test]
fn codex_weekly_only_rpc_uses_its_own_epoch_and_optional_credit_metadata() {
    // Synthetic epoch deliberately starts near midnight; weekly reset stays six days ahead.
    let at = 1_800_000_000;
    let reset = at + 6 * 86400 + 4 * 3600;
    let v = serde_json::json!({
        "accountId":"synthetic-not-exported",
        "rateLimits":{"primary":{"usedPercent":99,"windowDurationMins":300,"resetsAt":at+3600}},
        "rateLimitsByLimitId":{"codex":{
            "primary":{"usedPercent":23,"windowDurationMins":10080,"resetsAt":reset},
            "secondary":null,
            "credits":{"balance":"12345.6789","hasCredits":true,"unlimited":false}
        }},
        "rateLimitResetCredits":{"availableCount":3,"credits":[]}
    });
    let u = usage::parse_codex(&v).unwrap();
    assert_eq!(u.windows.len(), 1);
    assert_eq!(u.windows[0].name, "weekly");
    assert_eq!(u.windows[0].duration_minutes, Some(10080));
    assert_eq!(u.windows[0].resets_at, Some(reset));
    assert_eq!(u.used(at), Some(23.0));
    assert_eq!(
        u.credits.as_ref().unwrap().balance.as_deref(),
        Some("12345.6789")
    );
    assert_eq!(u.credits.as_ref().unwrap().automatic_reload, None);
    assert_eq!(u.available_usage_resets, Some(3));
    let json = serde_json::to_string(&u).unwrap();
    assert!(!json.contains("primary") && !json.contains("accountId"));
    let identity = aswap::identity::Identity::default();
    let cached = Cached {
        usage: u,
        fetched_at: at,
        ..Default::default()
    };
    for compact in [true, false] {
        let output = aswap::display::render(
            &[aswap::display::Row {
                provider: "codex",
                label: "synthetic",
                active: true,
                reserved: false,
                identity: &identity,
                duplicates: &[],
                cached: &cached,
            }],
            compact,
            100,
            false,
            at,
        );
        assert!(
            output.contains("weekly")
                && output.contains("23%")
                && output.contains("resets in 6d4h")
        );
        assert!(!output.contains("session") && !output.contains("primary"));
        assert!(output.contains("12,346 credits"));
        assert!(!output.contains("auto-reload"));
        assert!(output.contains("3 limit resets available"));
        let name = if compact {
            "codex-weekly-list"
        } else {
            "codex-weekly-status"
        };
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/snapshots/{name}.txt"));
        if std::env::var_os("ASWAP_UPDATE_SNAPSHOTS").is_some() {
            std::fs::write(&path, &output).unwrap();
        }
        assert_eq!(output, std::fs::read_to_string(path).unwrap());
    }
    assert_eq!(
        serde_json::to_value(&cached.usage).unwrap()["credits"]["balance"],
        "12345.6789"
    );
    let mut quiet = cached.clone();
    quiet.usage.available_usage_resets = Some(0);
    for reload in [None, Some(false), Some(true)] {
        quiet.usage.credits.as_mut().unwrap().automatic_reload = reload;
        let output = aswap::display::render(
            &[aswap::display::Row {
                provider: "codex",
                label: "synthetic",
                active: true,
                reserved: false,
                identity: &identity,
                duplicates: &[],
                cached: &quiet,
            }],
            false,
            100,
            false,
            at,
        );
        assert!(!output.contains("limit reset"));
        match reload {
            None => assert!(!output.contains("auto-reload")),
            Some(true) => assert!(output.contains("auto-reload on")),
            Some(false) => assert!(output.contains("auto-reload off")),
        }
    }
    let mut v = v;
    v["rateLimitsByLimitId"]["codex"]["credits"]["balance"] =
        serde_json::json!("arbitrary-private-text");
    assert_eq!(
        usage::parse_codex(&v).unwrap().credits.unwrap().balance,
        None
    );
    let unknown =
        usage::parse_codex(&serde_json::json!({"rateLimits":{"primary":{"usedPercent":1}}}))
            .unwrap();
    assert_eq!(unknown.windows[0].name, "quota");
    assert!(unknown.credits.is_none() && unknown.available_usage_resets.is_none());
}

#[test]
fn legacy_codex_cache_slot_names_are_upgraded_before_output() {
    let u: Usage = serde_json::from_value(serde_json::json!({"windows":[
        {"name":"primary","used_percent":12,"resets_at":1800500000,"duration_minutes":10080},
        {"name":"secondary","used_percent":7,"resets_at":null,"duration_minutes":null}
    ]}))
    .unwrap();
    assert_eq!(u.windows[0].name, "weekly");
    assert_eq!(u.windows[1].name, "quota");
    assert_eq!(u.windows[0].resets_at, Some(1800500000));
    assert!(u.credits.is_none());
    let serialized = serde_json::to_string(&u).unwrap();
    assert!(!serialized.contains("primary") && !serialized.contains("secondary"));
}
#[test]
fn provider_binary_override() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "provider_binary_child", "--nocapture"])
        .env("ASWAP_BIN_CHILD", "1")
        .env("ASWAP_CLAUDE_BIN", "/synthetic/real-claude")
        .env("ASWAP_CODEX_BIN", "")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
#[test]
fn provider_binary_child() {
    if std::env::var("ASWAP_BIN_CHILD").as_deref() != Ok("1") {
        return;
    }
    let profile = std::path::Path::new("/synthetic/profile");
    assert_eq!(
        Provider::Claude.command(profile).get_program(),
        "/synthetic/real-claude"
    );
    // Empty means unset: fall back to the PATH name.
    assert_eq!(Provider::Codex.command(profile).get_program(), "codex");
}
#[test]
fn duplicate_logins_share_one_fresh_fetch() {
    let t = tempfile::tempdir().unwrap();
    let store = Store::open(t.path().join("store")).unwrap();
    let (a, b) = (account("first"), account("alias"));
    {
        let _guard = store.lock().unwrap();
        let mut s = store.load().unwrap();
        s.accounts.extend([a.clone(), b.clone()]);
        store.save(&s).unwrap();
        for label in ["first", "alias"] {
            let profile = store.profile(Provider::Claude, label).unwrap();
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(profile.join(Provider::Claude.auth_file()), b"{}").unwrap();
            std::fs::write(
                profile.join(".claude.json"),
                br#"{"oauthAccount":{"accountUuid":"synthetic-same"}}"#,
            )
            .unwrap();
        }
    }
    usage::cached_with(&store, &a, 1000, |_| Ok(observation(42.0, 1000).usage)).unwrap();
    let shared = usage::cached_with(&store, &b, 1010, |_| panic!("alias fetched again")).unwrap();
    assert_eq!(shared.used(1010), Some(42.0));
    // Once the login's floor has passed (and the sibling's observation has
    // aged out), the alias fetches for itself.
    let interval = store.poll_interval_seconds();
    let own = usage::cached_with(&store, &b, 1000 + interval, |_| {
        Ok(observation(43.0, 1000 + interval).usage)
    })
    .unwrap();
    assert_eq!(own.used(1000 + interval), Some(43.0));

    let floor = usage::CLAUDE_USAGE_FLOOR;
    let (limit_at, alias_at) = (1000 + interval + floor, 1000 + interval + 2 * floor);
    usage::cached_mode_with(&store, &a, limit_at, true, |_| {
        Ok(weekly(100.0, Some(90_000), limit_at).usage)
    })
    .unwrap();
    usage::cached_mode_with(&store, &b, alias_at, true, |_| {
        Ok(observation(39.0, alias_at).usage)
    })
    .unwrap();
    // A sibling's newer partial snapshot cannot replace the known limit.
    let partial = usage::cached_with(&store, &a, alias_at + 100, |_| {
        panic!("polled within the floor")
    })
    .unwrap();
    assert_eq!(partial.fetched_at, limit_at);
    assert_eq!(partial.used(alias_at + 100), Some(100.0));
}

#[test]
fn codex_reset_credits_are_parsed_bounded_and_cached() {
    let v = serde_json::json!({
        "rateLimits":{"primary":{"usedPercent":100,"windowDurationMins":10080,"resetsAt":1_800_500_000u64}},
        "rateLimitResetCredits":{"availableCount":2,"credits":[
            {"id":"synthetic-credit-1","resetType":"codexRateLimits","status":"available","grantedAt":1_800_000_000u64,"expiresAt":1_802_000_000u64,"title":"Full reset (Weekly + 5 hr)","description":"Ready\u{7}to redeem"},
            {"id":"synthetic-credit-2","resetType":"somethingNew","status":"redeemed","grantedAt":1_800_000_000u64,"expiresAt":null,"title":null,"description":"   "},
            {"id":"bad id with spaces","resetType":"codexRateLimits","status":"available"},
            {"id":"","status":"available"}
        ]}
    });
    let u = usage::parse_codex(&v).unwrap();
    assert_eq!(u.available_usage_resets, Some(2));
    assert_eq!(u.reset_credits.len(), 2);
    let first = &u.reset_credits[0];
    assert!(first.available());
    assert_eq!(first.expires_at, Some(1_802_000_000));
    assert_eq!(first.description.as_deref(), Some("Readyto redeem"));
    let second = &u.reset_credits[1];
    assert_eq!(second.reset_type, "unknown");
    assert!(!second.available());
    assert!(second.title.is_none() && second.description.is_none());
    // Cache round trip, and caches written before credits existed still load.
    let back: Usage = serde_json::from_value(serde_json::to_value(&u).unwrap()).unwrap();
    assert_eq!(back.reset_credits, u.reset_credits);
    let old: Usage = serde_json::from_value(serde_json::json!({"windows":[]})).unwrap();
    assert!(old.reset_credits.is_empty());
    // At most 16 rows are kept.
    let many: Vec<_> = (0..40)
        .map(|i| serde_json::json!({"id":format!("c{i}"),"resetType":"codexRateLimits","status":"available"}))
        .collect();
    let v = serde_json::json!({"rateLimits":{"primary":{"usedPercent":1}},"rateLimitResetCredits":{"availableCount":40,"credits":many}});
    assert_eq!(usage::parse_codex(&v).unwrap().reset_credits.len(), 16);
}

#[test]
fn limit_block_reports_blocked_accounts_and_when_they_free_up() {
    let at = 1_800_000_000;
    let window = |used: f64, resets_at: Option<u64>| Window {
        name: "weekly".into(),
        used_percent: used,
        resets_at,
        duration_minutes: Some(10080),
        codex_slot: None,
    };
    let cache = |windows: Vec<Window>| Cached {
        usage: Usage {
            windows,
            ..Default::default()
        },
        fetched_at: at,
        ..Default::default()
    };
    assert_eq!(
        cache(vec![window(99.0, Some(at + 10))]).limit_block(at),
        None
    );
    assert_eq!(
        cache(vec![
            window(100.0, Some(at + 50)),
            Window {
                name: "session".into(),
                used_percent: 100.0,
                resets_at: Some(at + 20),
                duration_minutes: Some(300),
                codex_slot: None
            }
        ])
        .limit_block(at),
        Some(Some(at + 50))
    );
    assert_eq!(cache(vec![window(100.0, None)]).limit_block(at), Some(None));
    // A passed reset no longer blocks.
    assert_eq!(cache(vec![window(100.0, Some(at))]).limit_block(at), None);
    let mut limited = cache(vec![window(40.0, Some(at + 10))]);
    limited.error = Some("provider-limit".into());
    assert_eq!(limited.limit_block(at), Some(None));
}

/// A store with one Claude account, `one`, and no usable reading.
fn store_with_one() -> (tempfile::TempDir, Store, Account) {
    let t = tempfile::tempdir().unwrap();
    let store = Store::open(t.path().join("store")).unwrap();
    let a = account("one");
    let mut state = store.load().unwrap();
    state.accounts.push(a.clone());
    store.save(&state).unwrap();
    (t, store, a)
}

#[test]
fn a_usage_fetch_never_holds_the_store_lock() {
    let (_t, store, a) = store_with_one();
    let root = store.root.clone();
    let c = usage::cached_mode_with(&store, &a, 1000, true, |_| {
        // Another process (here: another open of the lock) must get the
        // store lock while the fetch is in flight.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let other = Store::open(root).unwrap();
            let _lock = other.lock().unwrap();
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(3))
            .expect("the store lock was held during the fetch");
        Ok(observation(10.0, 1000).usage)
    })
    .unwrap();
    assert_eq!(c.used(1000), Some(10.0));
}

#[test]
fn concurrent_reads_of_one_account_fetch_once() {
    let (_t, store, a) = store_with_one();
    let fetches = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let slow = scope.spawn(|| {
            usage::cached_mode_with(&store, &a, 1000, false, |_| {
                fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(600));
                Ok(observation(10.0, 1000).usage)
            })
            .unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        // While the first fetch runs, an unforced read returns at once with
        // the cache as it is, instead of fetching again or waiting.
        let started = std::time::Instant::now();
        let other = usage::cached_mode_with(&store, &a, 1000, false, |_| {
            fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(observation(99.0, 1000).usage)
        })
        .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_millis(300));
        assert_eq!(other.used(1000), None);
        assert_eq!(slow.join().unwrap().used(1000), Some(10.0));
    });
    assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 1);
    // A forced read (past the Claude floor) fetches itself.
    let at = 1000 + usage::CLAUDE_USAGE_FLOOR;
    let forced =
        usage::cached_mode_with(&store, &a, at, true, |_| Ok(observation(20.0, at).usage)).unwrap();
    assert_eq!(forced.used(at), Some(20.0));
}

#[test]
fn a_run_asks_about_a_refresh_without_the_store_lock_when_none_is_due() {
    let (_t, store, a) = store_with_one();
    let far = (aswap::now() + 86_400) * 1000;
    aswap::store::json_write(
        &store.profile(a.provider, &a.label).unwrap().join(a.provider.auth_file()),
        &serde_json::json!({"claudeAiOauth":{"accessToken":"synthetic","refreshToken":"synthetic-r","expiresAt":far}}),
    )
    .unwrap();
    let held = store.lock().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let root = store.root.clone();
    let account = a.clone();
    std::thread::spawn(move || {
        let other = Store::open(root).unwrap();
        tx.send(aswap::refresh::for_run(&other, &account).is_ok_and(|r| !r))
            .unwrap();
    });
    assert!(
        rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap(),
        "for_run waited on the store lock or refreshed"
    );
    drop(held);
}

#[test]
fn a_fetch_never_recreates_an_account_removed_meanwhile() {
    let (_t, store, a) = store_with_one();
    let profile = store.profile(a.provider, &a.label).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let c = usage::cached_mode_with(&store, &a, 1000, true, |_| {
        // `aswap remove` (or a rename) runs while the fetch is in flight.
        let _lock = store.lock().unwrap();
        let mut state = store.load().unwrap();
        state.accounts.clear();
        store.save(&state).unwrap();
        std::fs::remove_dir_all(&profile).unwrap();
        Ok(observation(10.0, 1000).usage)
    })
    .unwrap();
    assert_eq!(c.used(1000), Some(10.0));
    assert!(!profile.exists(), "the removed profile came back");
}

#[test]
fn a_fresh_read_is_the_providers_answer_never_a_cached_reading() {
    // A notice is confirmed only by a read answered after it (agy.3 review
    // (b)): an exhausted cache from the same second proves nothing.
    let temp = tempfile::tempdir().unwrap();
    let store = aswap::store::Store::open(temp.path().join("data/aswap")).unwrap();
    let account = aswap::store::Account {
        provider: aswap::provider::Provider::Codex,
        label: "one".into(),
    };
    let profile = store.profile(account.provider, &account.label).unwrap();
    aswap::store::private_dir(&profile).unwrap();
    aswap::store::json_write(
        &profile.join("auth.json"),
        &serde_json::json!({"tokens":{"access_token":"synthetic","account_id":"synthetic"}}),
    )
    .unwrap();
    let mut state = store.load().unwrap();
    state.accounts.push(account.clone());
    store.save(&state).unwrap();
    let at = aswap::now();
    let exhausted = aswap::usage::Usage {
        windows: vec![aswap::usage::Window {
            name: "weekly".into(),
            used_percent: 100.0,
            resets_at: Some(at + 3600),
            duration_minutes: Some(10080),
            codex_slot: None,
        }],
        ..Default::default()
    };
    aswap::store::json_write(
        &profile.join("usage-cache.json"),
        &aswap::usage::Cached {
            usage: exhausted.clone(),
            fetched_at: at,
            next_poll_at: at + 180,
            last_attempt: at,
            ..Default::default()
        },
    )
    .unwrap();
    // The provider can't be read: no answer, not the cached 100%.
    let failed = aswap::usage::fresh_read_with(&store, &account, at, |_| {
        Err(aswap::usage::Failure::new("network"))
    });
    assert!(failed.is_none());
    // The provider answers: that answer.
    let mut room = exhausted.clone();
    room.windows[0].used_percent = 20.0;
    let answered = aswap::usage::fresh_read_with(&store, &account, at, |_| Ok(room.clone()));
    assert_eq!(answered.unwrap().windows[0].used_percent, 20.0);
}

#[test]
fn an_account_denied_ordinary_usage_is_never_a_recovery_candidate() {
    // agy.4 review (9): a fresh cache at 10% that denies ordinary usage is
    // out of usage, so recovery never picks it.
    let at = aswap::now();
    let mut denied = aswap::usage::Usage {
        windows: vec![aswap::usage::Window {
            name: "weekly".into(),
            used_percent: 10.0,
            resets_at: Some(at + 3600),
            duration_minutes: Some(10080),
            codex_slot: None,
        }],
        ..Default::default()
    };
    assert_eq!(denied.used(at), Some(10.0));
    denied.ordinary_usage = aswap::usage::OrdinaryUsage::Denied;
    assert_eq!(denied.used(at), Some(100.0));
}

/// Two profiles of one login (and one other login) in a store, with a
/// counting fake standing in for the usage endpoint.
fn aliased_store(t: &std::path::Path) -> Store {
    let store = Store::open(t.join("store")).unwrap();
    let _guard = store.lock().unwrap();
    let mut s = store.load().unwrap();
    for (label, login) in [
        ("first", "synthetic-same"),
        ("alias", "synthetic-same"),
        ("other", "synthetic-other"),
    ] {
        s.accounts.push(account(label));
        let profile = store.profile(Provider::Claude, label).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join(Provider::Claude.auth_file()), b"{}").unwrap();
        std::fs::write(
            profile.join(".claude.json"),
            format!(r#"{{"oauthAccount":{{"accountUuid":"{login}"}}}}"#),
        )
        .unwrap();
    }
    store.save(&s).unwrap();
    store
}

#[test]
fn a_rate_limited_login_is_not_polled_again_through_its_alias() {
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    let calls = std::cell::Cell::new(0);
    let limited = |_: &std::path::Path| {
        calls.set(calls.get() + 1);
        Err(usage::Failure::http(429, 300))
    };
    let first = usage::cached_with(&store, &account("first"), 1000, limited).unwrap();
    assert_eq!(first.next_poll_at, 1900);
    // The alias honours the login's Retry-After: no second request, and its
    // own row says why, with the same retry time.
    let alias = usage::cached_with(&store, &account("alias"), 1010, limited).unwrap();
    assert_eq!(
        calls.get(),
        1,
        "the alias polled a rate-limited login again"
    );
    assert_eq!(alias.http_status, Some(429));
    assert_eq!(alias.retry_after, Some(300));
    assert_eq!(alias.next_poll_at, 1900);
    assert_eq!(alias.diagnostic().unwrap()["class"], "rate-limited");
    // Stored per profile: a later read of the alias keeps waiting.
    usage::cached_with(&store, &account("alias"), 1200, limited).unwrap();
    assert_eq!(calls.get(), 1);
    // Another login is not held back by it.
    usage::cached_with(&store, &account("other"), 1010, |_| {
        calls.set(calls.get() + 1);
        Ok(observation(10.0, 1010).usage)
    })
    .unwrap();
    assert_eq!(calls.get(), 2);
    // Once Retry-After has passed, the login is polled once more.
    let ok = |_: &std::path::Path| {
        calls.set(calls.get() + 1);
        Ok(observation(20.0, 1900).usage)
    };
    usage::cached_with(&store, &account("alias"), 1900, ok).unwrap();
    assert_eq!(calls.get(), 3);
    let first = usage::cached_with(&store, &account("first"), 1905, ok).unwrap();
    assert_eq!(
        calls.get(),
        3,
        "the first profile adopts its alias's reading"
    );
    assert_eq!(first.used(1905), Some(20.0));
    assert_eq!(first.error, None);
}

#[test]
fn forced_reads_of_aliases_poll_one_login_once() {
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    let (first, alias) = (account("first"), account("alias"));
    let e = Endpoint::new();
    // `usage --refresh` forces every row in turn.
    e.answer(Ok(observation(30.0, 1000).usage));
    usage::cached_mode_with(&store, &first, 1000, true, e.fetch()).unwrap();
    let row = usage::cached_mode_with(&store, &alias, 1002, true, e.fetch()).unwrap();
    assert_eq!(e.calls(), 1, "a forced alias read polled the login again");
    assert_eq!(row.used(1002), Some(30.0));
    // A forced pass that meets a 429 shares it too.
    e.answer(Err(usage::Failure::http(429, 120)));
    usage::cached_mode_with(&store, &first, 2000, true, e.fetch()).unwrap();
    let row = usage::cached_mode_with(&store, &alias, 2003, true, e.fetch()).unwrap();
    assert_eq!(e.calls(), 2);
    assert_eq!(row.http_status, Some(429));
    assert_eq!(row.next_poll_at, 2900);
    // Once the floor (and the Retry-After) has passed, a forced read asks.
    e.answer(Ok(observation(40.0, 2900).usage));
    usage::cached_mode_with(
        &store,
        &alias,
        2000 + store.poll_interval_seconds(),
        true,
        e.fetch(),
    )
    .unwrap();
    assert_eq!(e.calls(), 3);
}

/// A counting fake usage endpoint: each call returns the next answer.
struct Endpoint(
    std::cell::RefCell<Vec<std::result::Result<Usage, usage::Failure>>>,
    std::cell::Cell<usize>,
);
impl Endpoint {
    fn new() -> Self {
        Self(Default::default(), Default::default())
    }
    fn answer(&self, result: std::result::Result<Usage, usage::Failure>) -> &Self {
        self.0.borrow_mut().push(result);
        self
    }
    fn fetch(
        &self,
    ) -> impl FnOnce(&std::path::Path) -> std::result::Result<Usage, usage::Failure> + '_ {
        move |_| {
            self.1.set(self.1.get() + 1);
            self.0.borrow_mut().remove(0)
        }
    }
    fn calls(&self) -> usize {
        self.1.get()
    }
}

/// An alias's own auth failure is its own: a sibling's 429 or (forced)
/// success never replaces it, so its row still asks for a sign-in and a
/// re-login still clears its backoff. It still waits out the login's
/// usage Retry-After (not the floor: a 401 earns no 429).
#[test]
fn an_alias_keeps_its_own_auth_failure() {
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    let (first, alias) = (account("first"), account("alias"));
    let e = Endpoint::new();
    e.answer(Err(usage::Failure::http(401, 0)));
    let own = usage::cached_with(&store, &alias, 1000, e.fetch()).unwrap();
    assert_eq!(own.http_status, Some(401));
    e.answer(Err(usage::Failure::http(429, 3600)));
    usage::cached_mode_with(&store, &first, 1300, true, e.fetch()).unwrap();
    // During the login's Retry-After: no request, and still its own 401.
    let own = usage::cached_with(&store, &alias, 2000, e.fetch()).unwrap();
    assert_eq!(e.calls(), 2);
    assert_eq!(own.error.as_deref(), Some("http-401"));
    assert_eq!(own.http_status, Some(401));
    // A forced read right after a sibling's success: no adoption; a 401
    // row is not held by the floor (a 401 earns no 429), so it asks.
    e.answer(Ok(observation(10.0, 5000).usage));
    usage::cached_mode_with(&store, &first, 5000, true, e.fetch()).unwrap();
    e.answer(Err(usage::Failure::http(401, 0)));
    let own = usage::cached_mode_with(&store, &alias, 5005, true, e.fetch()).unwrap();
    assert_eq!(e.calls(), 4);
    assert_eq!(own.http_status, Some(401));
    assert_eq!(own.used(5005), None);
}

/// Only the usage endpoint's own 429 is shared, only while it lasts, and
/// only if it is newer than the alias's own last poll.
#[test]
fn only_a_current_newer_usage_429_is_shared() {
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    let (first, alias) = (account("first"), account("alias"));
    let cache = |store: &Store, label: &str, c: &Cached| {
        let path = store
            .profile(Provider::Claude, label)
            .unwrap()
            .join("usage-cache.json");
        aswap::store::json_write(&path, c).unwrap();
    };
    // A token endpoint's 429 is no usage rate limit.
    let e = Endpoint::new();
    e.answer(Err(usage::Failure {
        kind: "refresh-http-429",
        ..usage::Failure::http(429, 600)
    }));
    usage::cached_with(&store, &first, 1000, e.fetch()).unwrap();
    let row = usage::cached_with(&store, &alias, 1010, e.fetch()).unwrap();
    assert_eq!(row.http_status, None);
    assert_eq!(row.error, None);

    // A 429 whose next check is due (as after a sign-in) is not taken.
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    let mut lapsed = rate_limited(10.0, 90_000);
    lapsed.last_attempt = 1000;
    lapsed.next_poll_at = 1005;
    cache(&store, "first", &lapsed);
    let row = usage::cached_mode_with(&store, &alias, 1010, true, |_| panic!("floor")).unwrap();
    assert_eq!(row.error, None);

    // An older 429 never overrides a reading the alias took since.
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    let mut older = rate_limited(10.0, 90_000);
    older.last_attempt = 1000;
    older.next_poll_at = 4600;
    cache(&store, "first", &older);
    let mut newer = weekly(20.0, Some(90_000), 1500);
    newer.last_attempt = 1500;
    cache(&store, "alias", &newer);
    let row =
        usage::cached_with(&store, &alias, 1500 + usage::TTL, |_| panic!("Retry-After")).unwrap();
    assert_eq!(row.error, None, "an older 429 replaced a newer reading");
    assert_eq!(row.fetched_at, 1500);
}

/// A forced read polls again exactly when the login's floor has passed.
#[test]
fn a_forced_read_past_the_floor_polls() {
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    let floor = usage::CLAUDE_USAGE_FLOOR;
    let e = Endpoint::new();
    e.answer(Ok(observation(10.0, 1000).usage));
    usage::cached_mode_with(&store, &account("first"), 1000, true, e.fetch()).unwrap();
    usage::cached_mode_with(&store, &account("alias"), 1000 + floor - 1, true, e.fetch()).unwrap();
    assert_eq!(e.calls(), 1);
    e.answer(Ok(observation(20.0, 1000 + floor).usage));
    let row =
        usage::cached_mode_with(&store, &account("alias"), 1000 + floor, true, e.fetch()).unwrap();
    assert_eq!(e.calls(), 2);
    assert_eq!(row.used(1000 + floor), Some(20.0));
}

/// Two Codex profiles in one workspace (synthetic: same account_id,
/// different members). Their identity is the workspace, not the member,
/// so they are "aliases": the 429 and forced-read sharing is Claude's only.
/// Documents the pre-existing behaviour too: an unforced read still adopts
/// the other member's successful reading.
#[test]
fn codex_members_of_one_workspace_share_no_429_and_no_forced_read() {
    let t = tempfile::tempdir().unwrap();
    let store = Store::open(t.path().join("store")).unwrap();
    let codex = |label: &str| Account {
        provider: Provider::Codex,
        label: label.into(),
    };
    {
        let _guard = store.lock().unwrap();
        let mut s = store.load().unwrap();
        for (label, member) in [("one", "a"), ("two", "b")] {
            s.accounts.push(codex(label));
            let profile = store.profile(Provider::Codex, label).unwrap();
            std::fs::create_dir_all(&profile).unwrap();
            std::fs::write(
                profile.join(Provider::Codex.auth_file()),
                format!(
                    r#"{{"email":"member-{member}@example.com","tokens":{{"account_id":"synthetic-workspace"}}}}"#
                ),
            )
            .unwrap();
        }
        store.save(&s).unwrap();
    }
    let e = Endpoint::new();
    e.answer(Err(usage::Failure::http(429, 600)));
    usage::cached_with(&store, &codex("one"), 1000, e.fetch()).unwrap();
    e.answer(Ok(observation(10.0, 1010).usage));
    let two = usage::cached_with(&store, &codex("two"), 1010, e.fetch()).unwrap();
    assert_eq!(e.calls(), 2, "a 429 was shared across workspace members");
    assert_eq!(two.error, None);
    e.answer(Ok(observation(20.0, 1020).usage));
    usage::cached_mode_with(&store, &codex("one"), 1020, true, e.fetch()).unwrap();
    e.answer(Ok(observation(30.0, 1025).usage));
    usage::cached_mode_with(&store, &codex("two"), 1025, true, e.fetch()).unwrap();
    assert_eq!(
        e.calls(),
        4,
        "a forced read was shared across workspace members"
    );
    // Pre-existing (not changed here): an unforced read adopts the other
    // member's fresh success.
    let one = usage::cached_with(
        &store,
        &codex("one"),
        1020 + store.poll_interval_seconds(),
        |_| panic!("pre-existing success sharing changed"),
    )
    .unwrap();
    assert_eq!(one.used(1025 + 10), Some(30.0));
}

/// A store with one agy login whose access token has aged out while its
/// refresh token remains, and a fake agy: `models` runs agy's refresh flow
/// (rewriting the login, or failing as an unreachable token endpoint does,
/// by the `mode` file), `-p /usage` answers a quota. Each call is counted.
struct StaleAgy {
    root: tempfile::TempDir,
}
impl StaleAgy {
    fn new(mode: &str) -> Self {
        use serde_json::json;
        use std::{fs, os::unix::fs::PermissionsExt};
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let store = Store::open(root.join("agy-store")).unwrap();
        let account = Account {
            provider: Provider::Agy,
            label: "synthetic".into(),
        };
        let mut state = store.load().unwrap();
        state.accounts.push(account.clone());
        store.save(&state).unwrap();
        let profile = store.profile(Provider::Agy, &account.label).unwrap();
        aswap::store::json_write(
            &profile.join(Provider::Agy.auth_file()),
            &json!({
                "auth_method":"consumer",
                "id_token_email":"fake@example.com",
                "token":{"access_token":"synthetic-access",
                    "refresh_token":"synthetic-refresh","expiry":"2026-01-01T00:00:00Z"}
            }),
        )
        .unwrap();
        fs::write(root.join("mode"), mode).unwrap();
        let shell = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("sh"))
            .find(|path| path.is_file())
            .unwrap();
        let response = json!({
            "status":"SUCCESS", "conversation_id":"", "num_turns":0,
            "command":{"name":"usage","data":{"groups":[{"buckets":[
                {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.75,
                    "reset_time":"2099-01-01T00:00:00Z"}
            ]}]}}
        });
        let control = root.display();
        let program = root.join("synthetic-agy");
        fs::write(
            &program,
            format!(
                r#"#!{shell}
gemini=; log=
for a in "$@"; do
  case "$a" in
    --gemini_dir=*) gemini=${{a#--gemini_dir=}} ;;
    --log-file=*) log=${{a#--log-file=}} ;;
  esac
done
auth="$gemini/antigravity-cli/antigravity-oauth-token"
case " $* " in
  *" --version "*) echo 1.5.13 ;;
  *" models "*)
    echo renewal >> "{control}/calls"
    case "$(cat "{control}/mode")" in
      ok) printf '%s' '{{"auth_method":"consumer","id_token_email":"fake@example.com","token":{{"access_token":"synthetic-renewed","refresh_token":"synthetic-refresh","token_type":"Bearer","expiry":"2099-01-01T00:00:00Z"}}}}' > "$auth"
          echo 'Error: Eligibility check failed' ;;
      *) echo 'W browser.go:258] token refresh failed: oauth2: "backend_error"' >> "$log"
         echo 'Error: Please sign in to view available models.'; exit 1 ;;
    esac ;;
  *" -p /usage --output-format json "*)
    echo usage >> "{control}/calls"
    grep -q synthetic-renewed "$auth" || exit 3
    printf '%s\n' '{response}' ;;
  *) exit 1 ;;
esac
"#,
                shell = shell.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let config = root.join("config");
        fs::create_dir_all(config.join("aswap")).unwrap();
        fs::write(
            config.join("aswap/config.toml"),
            format!(
                "[stores.agy]\nroot = {:?}\nprivate_root = {:?}\nprogram = {program:?}\n",
                store.root,
                root.join("agy-private"),
            ),
        )
        .unwrap();
        Self { root: t }
    }
    /// `aswap usage agy --refresh --json`: the account's row.
    fn usage(&self) -> serde_json::Value {
        let root = self.root.path();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_aswap"))
            .args([
                "usage",
                "agy",
                "--account",
                "synthetic",
                "--refresh",
                "--json",
            ])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("legacy-data"))
            .env("ASWAP_AGY_BIN", root.join("missing-agy"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        status["accounts"][0].clone()
    }
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// An idle agy login with an aged-out access token (refresh token present)
/// is renewed by a usage check, which then reads its quota, instead of
/// staying "stale" until something runs it.
#[test]
fn a_usage_check_renews_a_stale_agy_login_and_reads_its_quota() {
    let agy = StaleAgy::new("ok");
    let row = agy.usage();
    assert_eq!(agy.calls(), ["renewal", "usage"], "{row}");
    assert!(row["usage_error"].is_null(), "{row}");
    let bucket = &row["usage"]["windows"][0];
    assert_eq!(bucket["name"], "gemini-weekly", "{row}");
    assert_eq!(bucket["used_percent"], 25.0);
}

/// A renewal that failed without a verdict says so until the renewal can
/// try again (RENEW_INTERVAL later), never "stale; renews on the next
/// check" in between, and the row's next check is that retry.
#[test]
fn a_failed_agy_renewal_is_reported_until_its_retry() {
    let agy = StaleAgy::new("backend");
    let started = aswap::now();
    let row = agy.usage();
    assert_eq!(agy.calls(), ["renewal"], "{row}");
    assert_eq!(
        row["usage_error"]["class"], "agy-refresh-unavailable",
        "{row}"
    );
    let next = row["next_poll_at"].as_u64().unwrap();
    assert!(
        next >= started + aswap::agy::RENEW_INTERVAL,
        "next check {}s after the failure, renewal retries after {}s: {row}",
        next - started,
        aswap::agy::RENEW_INTERVAL
    );
    // Asked again during the cooldown: still the failure, and nothing run.
    let row = agy.usage();
    assert_eq!(agy.calls(), ["renewal"], "{row}");
    assert_eq!(
        row["usage_error"]["class"], "agy-refresh-unavailable",
        "{row}"
    );
}

/// A reading whose usage check is now rate-limited (the usage endpoint's
/// 429): last known `p`% with a weekly window resetting at `reset`.
fn rate_limited(p: f64, reset: u64) -> Cached {
    let mut c = weekly(p, Some(reset), 1000);
    c.error = Some("http-429".into());
    c.http_status = Some(429);
    c.retry_after = Some(2500);
    c.last_attempt = 4000;
    c.next_poll_at = 6500;
    c
}

/// Every known account is spent: an exhausted session may move to one whose
/// usage check is rate-limited, if its last reading (this weekly window)
/// was under the threshold, the lowest first.
#[test]
fn an_exhausted_session_moves_to_a_rate_limited_account_last_known_below_threshold() {
    let at = 5000;
    let settings = Auto::default();
    let pick = |entries: &[(Account, Cached)]| {
        usage::choose("current", entries, &settings, at, true, None).map(|a| a.label.clone())
    };
    let spent = [
        (account("current"), weekly(100.0, Some(9000), at)),
        (account("spent"), weekly(100.0, Some(9000), at)),
        (account("high"), weekly(95.0, Some(9000), at)),
    ];
    let with = |extra: Vec<(Account, Cached)>| {
        let mut entries = spent.to_vec();
        entries.extend(extra);
        entries
    };
    assert_eq!(
        pick(&with(vec![
            (account("limited-ten"), rate_limited(10.0, 9000)),
            (account("limited-zero"), rate_limited(0.0, 9000)),
        ]))
        .as_deref(),
        Some("limited-zero")
    );
    // Never over a known account under the threshold.
    assert_eq!(
        pick(&with(vec![
            (account("limited-zero"), rate_limited(0.0, 9000)),
            (account("good"), weekly(50.0, Some(9000), at)),
        ]))
        .as_deref(),
        Some("good")
    );
    // A reading from a weekly window that has since reset says nothing now.
    // (its session window, which never reset, does not stand in for it).
    let past = rate_limited(0.0, 4500);
    assert_eq!(
        pick(&with(vec![(account("past"), past)])).as_deref(),
        Some("high")
    );
    // Last known over the threshold.
    assert_eq!(
        pick(&with(vec![(account("over"), rate_limited(92.0, 9000))])).as_deref(),
        Some("high")
    );
    // Auth failures, a token endpoint's 429 and a provider's limit notice
    // (an inference rejection) are no rate-limited usage check.
    for (error, status) in [
        ("http-401", 401),
        ("refresh-http-429", 429),
        ("provider-limit", 429),
    ] {
        let mut c = rate_limited(0.0, 9000);
        c.error = Some(error.into());
        c.http_status = Some(status);
        assert_eq!(
            pick(&with(vec![(account("other"), c)])).as_deref(),
            Some("high"),
            "{error}"
        );
    }
    // A session with room never moves for it.
    let calm = [
        (account("current"), weekly(40.0, Some(9000), at)),
        (account("limited-zero"), rate_limited(0.0, 9000)),
    ];
    assert!(usage::choose("current", &calm, &settings, at, false, None).is_none());
}

/// A Claude alias waiting out its own 429 still takes its sibling's fresh
/// reading (no request): an alias of a spent login never looks like a
/// rate-limited account with room.
#[test]
fn a_rate_limited_alias_of_a_spent_login_takes_the_spent_reading() {
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    // As stored before aliases shared a 429: the alias waits out its own
    // (last known 0%), while its sibling has read the login spent since.
    let cache = |label: &str, c: &Cached| {
        let path = store
            .profile(Provider::Claude, label)
            .unwrap()
            .join("usage-cache.json");
        aswap::store::json_write(&path, c).unwrap();
    };
    cache("alias", &rate_limited(0.0, 90_000));
    cache("first", &weekly(100.0, Some(90_000), 4100));
    let alias = usage::cached_with(&store, &account("alias"), 4110, |_| panic!("polled")).unwrap();
    assert_eq!(alias.error, None, "the alias kept its 429");
    assert_eq!(alias.used(4110), Some(100.0));
}

#[test]
fn a_rate_limited_row_says_last_known_and_rate_limited() {
    let c = rate_limited(12.0, 9000);
    let rendered = aswap::display::render(
        &[aswap::display::Row {
            provider: "claude",
            label: "synthetic",
            active: false,
            reserved: false,
            identity: &aswap::identity::Identity::default(),
            duplicates: &[],
            cached: &c,
        }],
        false,
        120,
        false,
        5000,
    );
    assert!(
        rendered.contains("last known 12%, usage check rate-limited"),
        "{rendered}"
    );
}

/// One Claude profile whose access token expired at 500 (with or without
/// its refresh token) while its usage check waits out a 429 until 3500.
fn expired_claude(refresh_token: bool) -> (tempfile::TempDir, Store, Account) {
    let t = tempfile::tempdir().unwrap();
    let store = Store::open(t.path().join("store")).unwrap();
    let a = account("expired");
    let _guard = store.lock().unwrap();
    let mut s = store.load().unwrap();
    s.accounts.push(a.clone());
    store.save(&s).unwrap();
    let profile = store.profile(Provider::Claude, "expired").unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let mut oauth = serde_json::json!({"accessToken":"synthetic-a","expiresAt":500_000u64});
    if refresh_token {
        oauth["refreshToken"] = "synthetic-r".into();
    }
    aswap::store::json_write(
        &profile.join(Provider::Claude.auth_file()),
        &serde_json::json!({ "claudeAiOauth": oauth }),
    )
    .unwrap();
    let mut c = rate_limited(0.0, 9000);
    c.next_poll_at = 3500;
    aswap::store::json_write(&profile.join("usage-cache.json"), &c).unwrap();
    drop(_guard);
    (t, store, a)
}
fn renew_to(store: &Store, expires_at: u64) {
    let path = store
        .profile(Provider::Claude, "expired")
        .unwrap()
        .join(Provider::Claude.auth_file());
    let mut auth: serde_json::Value = aswap::store::json_read(&path).unwrap();
    auth["claudeAiOauth"]["expiresAt"] = (expires_at * 1000).into();
    aswap::store::json_write(&path, &auth).unwrap();
}

/// A usage 429 backoff must not stop an idle login's renewal: the login is
/// renewed (one token request, no usage request) and its Retry-After kept.
#[test]
fn an_expired_claude_login_renews_while_its_usage_check_waits_out_a_429() {
    let (_t, store, a) = expired_claude(true);
    let refreshes = std::cell::Cell::new(0);
    let row = usage::cached_mode_refreshing(
        &store,
        &a,
        1000,
        false,
        |_| {
            refreshes.set(refreshes.get() + 1);
            renew_to(&store, 90_000);
            Ok(true)
        },
        |_| panic!("polled usage during its Retry-After"),
    )
    .unwrap();
    assert_eq!(refreshes.get(), 1, "the expired login was not renewed");
    assert_eq!(usage::local_login(&store, &a, 1000), usage::Login::Valid);
    assert_eq!(row.http_status, Some(429));
    assert_eq!(row.next_poll_at, 3500);
}

/// A login that could not renew is judged by that, over its cached 429:
/// its row says so, and it is no rate-limited fallback.
#[test]
fn a_cached_429_never_hides_an_expired_claude_login() {
    let at = 1000;
    let settings = Auto::default();
    let spent = (account("current"), weekly(100.0, Some(9000), at));
    // No refresh token: expired.
    let (_t, store, a) = expired_claude(false);
    assert_eq!(usage::local_login(&store, &a, at), usage::Login::Expired);
    let row =
        usage::cached_mode_refreshing(&store, &a, at, false, |_| Ok(false), |_| panic!("polled"))
            .unwrap();
    assert_eq!(row.diagnostic().unwrap()["class"], "claude-login-expired");
    let entries = [spent.clone(), (a.clone(), row.clone())];
    assert!(usage::choose("current", &entries, &settings, at, true, None).is_none());
    let text = render(&row, at);
    assert!(text.contains("Claude login expired"), "{text}");
    assert!(!text.contains("rate-limited"), "{text}");
    // A refresh that fails: the failure, not the 429.
    let (_t, store, a) = expired_claude(true);
    let row = usage::cached_mode_refreshing(
        &store,
        &a,
        at,
        false,
        |_| Err(usage::Failure::new("refresh-http-error")),
        |_| panic!("polled"),
    )
    .unwrap();
    assert!(!usage::rate_limited_last_known(&row, at).is_some());
    let entries = [spent.clone(), (a.clone(), row.clone())];
    assert!(usage::choose("current", &entries, &settings, at, true, None).is_none());
    assert!(!render(&row, at).contains("rate-limited"));
    // Renewable but not renewed here (no refresh owner): still a fallback
    // (a run renews it), and its row says it is stale, not rate-limited.
    let (_t, store, a) = expired_claude(true);
    assert_eq!(usage::local_login(&store, &a, at), usage::Login::Renewable);
    let row =
        usage::cached_mode_refreshing(&store, &a, at, false, |_| Ok(false), |_| panic!("polled"))
            .unwrap();
    let entries = [spent, (a.clone(), row.clone())];
    assert_eq!(
        usage::choose("current", &entries, &settings, at, true, None).map(|a| a.label.as_str()),
        Some("expired")
    );
    let shown = usage::judged(row, usage::local_login(&store, &a, at), true);
    let text = render(&shown, at);
    assert!(
        text.contains("Claude access token expired; renews"),
        "{text}"
    );
}
fn render(c: &Cached, at: u64) -> String {
    aswap::display::render(
        &[aswap::display::Row {
            provider: "claude",
            label: "synthetic",
            active: false,
            reserved: false,
            identity: &aswap::identity::Identity::default(),
            duplicates: &[],
            cached: c,
        }],
        false,
        120,
        false,
        at,
    )
}

/// A Claude login is asked at most once per CLAUDE_USAGE_FLOOR, by any of
/// its profiles, forced reads and passed resets included, and never during
/// its usage Retry-After; a forced read meanwhile is served from cache.
#[test]
fn claude_usage_is_polled_at_most_once_per_floor_per_login() {
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    let (first, alias) = (account("first"), account("alias"));
    let floor = usage::CLAUDE_USAGE_FLOOR;
    let e = Endpoint::new();
    e.answer(Ok(weekly(10.0, Some(1050), 1000).usage));
    usage::cached_with(&store, &first, 1000, e.fetch()).unwrap();
    for (who, at) in [(&first, 1100), (&alias, 1200), (&first, 1000 + floor - 1)] {
        // Forced, and past the weekly reset at 1050: still no request.
        let row =
            usage::cached_mode_with(&store, who, at, true, |_| panic!("polled at {at}")).unwrap();
        if who.label == "first" {
            assert_eq!(row.fetched_at, 1000);
        }
    }
    assert_eq!(e.calls(), 1);
    e.answer(Err(usage::Failure::http(429, 2500)));
    usage::cached_mode_with(&store, &alias, 1000 + floor, true, e.fetch()).unwrap();
    assert_eq!(e.calls(), 2);
    // A forced read never cuts a Retry-After short.
    for who in [&first, &alias] {
        let row = usage::cached_mode_with(&store, who, 1000 + floor + 1000, true, |_| {
            panic!("polled during Retry-After")
        })
        .unwrap();
        assert_eq!(row.http_status, Some(429));
    }
    // Other providers keep their own cadence.
    let t = tempfile::tempdir().unwrap();
    let store = Store::open(t.path().join("store")).unwrap();
    let codex = Account {
        provider: Provider::Codex,
        label: "solo".into(),
    };
    {
        let _guard = store.lock().unwrap();
        let mut s = store.load().unwrap();
        s.accounts.push(codex.clone());
        store.save(&s).unwrap();
    }
    let e = Endpoint::new();
    e.answer(Ok(observation(10.0, 1000).usage))
        .answer(Ok(observation(20.0, 1010).usage));
    usage::cached_mode_with(&store, &codex, 1000, true, e.fetch()).unwrap();
    usage::cached_mode_with(&store, &codex, 1010, true, e.fetch()).unwrap();
    assert_eq!(e.calls(), 2);
}

/// A confirming read (a limit notice's) never asks a Claude login during
/// its usage Retry-After, by any of its profiles: it has no answer.
#[test]
fn a_confirming_read_waits_out_the_logins_retry_after() {
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    let path = store
        .profile(Provider::Claude, "first")
        .unwrap()
        .join("usage-cache.json");
    aswap::store::json_write(&path, &rate_limited(10.0, 90_000)).unwrap();
    for who in ["first", "alias"] {
        let reading = usage::fresh_read_with(&store, &account(who), 5000, |_| {
            panic!("asked during Retry-After")
        });
        assert!(reading.is_none());
    }
    // After it, the provider is asked.
    let reading = usage::fresh_read_with(&store, &account("alias"), 6500, |_| {
        Ok(observation(10.0, 6500).usage)
    });
    assert!(reading.is_some());
}

/// A synthetic Claude login file with the given tokens.
fn claude_login(store: &Store, label: &str, access: &str) {
    let path = store
        .profile(Provider::Claude, label)
        .unwrap()
        .join(Provider::Claude.auth_file());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    aswap::store::json_write(
        &path,
        &serde_json::json!({"claudeAiOauth":{"accessToken":access,
            "refreshToken":"synthetic-r","expiresAt":99_999_999_000u64}}),
    )
    .unwrap();
}

/// A profile's own 401 stays until its credential changes: a later usage
/// 429 adds its Retry-After but never replaces the 401, and a changed
/// login (by any path) clears it, the login's Retry-After still honoured.
#[test]
fn a_401_is_sticky_until_the_credential_changes() {
    let (_t, store, a) = store_with_one();
    claude_login(&store, "one", "synthetic-a1");
    let e = Endpoint::new();
    e.answer(Err(usage::Failure::http(401, 0)));
    usage::cached_with(&store, &a, 1000, e.fetch()).unwrap();
    e.answer(Err(usage::Failure::http(429, 600)));
    let row = usage::cached_with(&store, &a, 2000, e.fetch()).unwrap();
    assert_eq!(e.calls(), 2);
    assert_eq!(row.error.as_deref(), Some("http-401"), "a 429 hid the 401");
    assert_eq!(row.http_status, Some(401));
    assert!(row.next_poll_at >= 2900);
    // The same credential: the 401 stays.
    {
        let _lock = store.lock().unwrap();
        usage::credentials_changed(&store, &a).unwrap();
    }
    let row = usage::cached_with(&store, &a, 2100, |_| panic!("Retry-After")).unwrap();
    assert_eq!(row.http_status, Some(401));
    // A re-login (new access token, written by any path): no longer 401;
    // the login's Retry-After still holds, then it is asked again.
    claude_login(&store, "one", "synthetic-a2");
    let row = usage::cached_with(&store, &a, 2200, |_| panic!("Retry-After")).unwrap();
    assert_ne!(row.http_status, Some(401), "a changed login kept its 401");
    assert_ne!(row.error.as_deref(), Some("http-401"));
    e.answer(Ok(observation(10.0, 2900).usage));
    let row = usage::cached_with(&store, &a, 2900, e.fetch()).unwrap();
    assert_eq!(e.calls(), 3);
    assert_eq!(row.used(2900), Some(10.0));
    // credentials_changed on a changed login clears a 401 at once.
    e.answer(Err(usage::Failure::http(401, 0)));
    usage::cached_mode_with(&store, &a, 5000, true, e.fetch()).unwrap();
    claude_login(&store, "one", "synthetic-a3");
    {
        let _lock = store.lock().unwrap();
        usage::credentials_changed(&store, &a).unwrap();
    }
    let path = store
        .profile(Provider::Claude, "one")
        .unwrap()
        .join("usage-cache.json");
    let stored: Cached = aswap::store::json_read(&path).unwrap();
    assert_eq!(stored.error, None);
    assert!(stored.next_poll_at <= aswap::now());
    // The hash of the login a 401 was answered for is stored only as that.
    e.answer(Err(usage::Failure::http(401, 0)));
    usage::cached_mode_with(&store, &a, 9000, true, e.fetch()).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("synthetic-a3") && !text.contains("synthetic-r"));
    let stored: Cached = aswap::store::json_read(&path).unwrap();
    assert_eq!(stored.auth_digest.as_deref().map(str::len), Some(16));
}

/// A renewal that fails during a usage 429 records its failure, but the
/// 429's Retry-After still holds every read, forced ones too.
#[test]
fn a_failed_renewal_never_opens_a_running_retry_after() {
    let (_t, store, a) = store_with_one();
    let path = store
        .profile(Provider::Claude, "one")
        .unwrap()
        .join(Provider::Claude.auth_file());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    aswap::store::json_write(
        &path,
        &serde_json::json!({"claudeAiOauth":{"accessToken":"synthetic-a",
            "refreshToken":"synthetic-r","expiresAt":500_000u64}}),
    )
    .unwrap();
    let e = Endpoint::new();
    e.answer(Err(usage::Failure::http(429, 3000)));
    let never = |_: bool| -> std::result::Result<bool, usage::Failure> { Ok(false) };
    usage::cached_mode_refreshing(&store, &a, 1000, false, never, e.fetch()).unwrap();
    let failing = |_: bool| -> std::result::Result<bool, usage::Failure> {
        Err(usage::Failure::new("refresh-http-error"))
    };
    let row = usage::cached_mode_refreshing(&store, &a, 1400, false, failing, e.fetch()).unwrap();
    assert_eq!(row.error.as_deref(), Some("refresh-http-error"));
    for (at, force) in [(1500, true), (3999, true), (2000, false)] {
        usage::cached_mode_refreshing(&store, &a, at, force, never, |_| {
            panic!("asked at {at} inside the Retry-After")
        })
        .unwrap();
    }
    assert_eq!(e.calls(), 1);
}

/// A re-login's first read is due at once, floor or not: a 401 earns no
/// usage 429, and the new login should be read.
#[test]
fn a_relogin_is_read_at_once() {
    let (_t, store, a) = store_with_one();
    claude_login(&store, "one", "synthetic-a1");
    let e = Endpoint::new();
    e.answer(Err(usage::Failure::http(401, 0)));
    usage::cached_with(&store, &a, 1000, e.fetch()).unwrap();
    // A 401 row is not held for the floor (forced read of the same login).
    e.answer(Err(usage::Failure::http(401, 0)));
    usage::cached_mode_with(&store, &a, 1010, true, e.fetch()).unwrap();
    assert_eq!(e.calls(), 2);
    // New login right after that 401, noticed on a forced read: asked.
    claude_login(&store, "one", "synthetic-a2");
    e.answer(Err(usage::Failure::http(401, 0)));
    usage::cached_mode_with(&store, &a, 1020, true, e.fetch()).unwrap();
    assert_eq!(e.calls(), 3);
    // Then one more new login, noticed on an unforced read: asked at once.
    claude_login(&store, "one", "synthetic-a2b");
    e.answer(Ok(observation(10.0, 1100).usage));
    let row = usage::cached_with(&store, &a, 1100, e.fetch()).unwrap();
    assert_eq!(e.calls(), 4);
    assert_eq!(row.used(1100), Some(10.0));
    // New login, installed with credentials_changed: the next read asks.
    e.answer(Err(usage::Failure::http(401, 0)));
    usage::cached_mode_with(&store, &a, 1500, true, e.fetch()).unwrap();
    claude_login(&store, "one", "synthetic-a3");
    {
        let _lock = store.lock().unwrap();
        usage::credentials_changed(&store, &a).unwrap();
    }
    e.answer(Ok(observation(20.0, 1510).usage));
    let row = usage::cached_with(&store, &a, 1510, e.fetch()).unwrap();
    assert_eq!(e.calls(), 6);
    assert_eq!(row.used(1510), Some(20.0));
}

/// Surviving mutations of the rate-limited fallback and of judged().
#[test]
fn the_rate_limited_fallback_and_judged_edges() {
    let at = 5000;
    let settings = Auto::default();
    let pick = |entries: &[(Account, Cached)], limited: bool| {
        usage::choose("current", entries, &settings, at, limited, None).map(|a| a.label.clone())
    };
    // Only on a forced switch: over the threshold but not spent, no move.
    let mut over = weekly(95.0, Some(9000), at);
    over.fetched_at = at;
    let entries = [
        (account("current"), over.clone()),
        (account("high"), weekly(95.0, Some(9000), at)),
        (account("limited-zero"), rate_limited(0.0, 9000)),
    ];
    assert_eq!(pick(&entries, false), None);
    // Never the current account itself.
    let entries = [
        (account("current"), rate_limited(0.0, 9000)),
        (account("high"), weekly(95.0, Some(9000), at)),
    ];
    assert_eq!(pick(&entries, true).as_deref(), Some("high"));
    // Denied ordinary usage is spent, whatever its percentages.
    let mut denied = rate_limited(0.0, 9000);
    denied.usage.ordinary_usage = usage::OrdinaryUsage::Denied;
    let entries = [
        (account("current"), weekly(100.0, Some(9000), at)),
        (account("high"), weekly(95.0, Some(9000), at)),
        (account("denied"), denied),
    ];
    assert_eq!(pick(&entries, true).as_deref(), Some("high"));
    // judged() never replaces an auth failure.
    let mut auth = rate_limited(0.0, 9000);
    auth.error = Some("http-401".into());
    auth.http_status = Some(401);
    for login in [usage::Login::Expired, usage::Login::Renewable] {
        let shown = usage::judged(auth.clone(), login, true);
        assert_eq!(shown.error.as_deref(), Some("http-401"));
        assert_eq!(shown.http_status, Some(401));
    }
}

/// An alias waiting out its own 429 keeps its own retry time even when a
/// sibling's newer 429 ends sooner.
#[test]
fn an_alias_in_its_own_retry_after_keeps_it() {
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    let write = |label: &str, c: &Cached| {
        let path = store
            .profile(Provider::Claude, label)
            .unwrap()
            .join("usage-cache.json");
        aswap::store::json_write(&path, c).unwrap();
    };
    write("alias", &rate_limited(10.0, 90_000)); // last 4000, next 6500
    let mut sooner = rate_limited(10.0, 90_000);
    sooner.last_attempt = 4500;
    sooner.next_poll_at = 5000;
    write("first", &sooner);
    let row = usage::cached_with(&store, &account("alias"), 4600, |_| panic!("polled")).unwrap();
    assert_eq!(row.next_poll_at, 6500);
}

/// A forced read past the Claude floor repairs an undecodable cache.
#[test]
fn a_forced_claude_read_past_the_floor_repairs_an_undecodable_cache() {
    let (_t, store, a) = store_with_one();
    let path = store
        .profile(a.provider, &a.label)
        .unwrap()
        .join("usage-cache.json");
    let flat = serde_json::to_vec(&flat_limit_cache()).unwrap();
    let at = 1100 + usage::CLAUDE_USAGE_FLOOR;
    for bytes in [flat.as_slice(), br#"{"truncated":"#, br#"{"usage":42}"#] {
        aswap::store::atomic(&path, bytes).unwrap();
        let cache = usage::cached_mode_with(&store, &a, at, true, |_| {
            Ok(weekly(39.0, Some(99_999), at).usage)
        })
        .unwrap();
        assert_eq!(cache.used(at), Some(39.0));
        let repaired: Cached = aswap::store::json_read(&path).unwrap();
        assert_eq!(repaired.used(at), Some(39.0));
    }
}

/// A 401 row that met a usage 429 keeps its 401, and the 429's Retry-After
/// still holds forced and confirming reads.
#[test]
fn a_sticky_401_still_waits_out_its_usage_retry_after() {
    let (_t, store, a) = store_with_one();
    claude_login(&store, "one", "synthetic-a1");
    let e = Endpoint::new();
    e.answer(Err(usage::Failure::http(401, 0)))
        .answer(Err(usage::Failure::http(429, 3000)));
    usage::cached_with(&store, &a, 1000, e.fetch()).unwrap();
    let row = usage::cached_with(&store, &a, 1400, e.fetch()).unwrap();
    assert_eq!(row.http_status, Some(401));
    usage::cached_mode_with(&store, &a, 1800, true, |_| {
        panic!("forced inside Retry-After")
    })
    .unwrap();
    assert!(usage::fresh_read_with(&store, &a, 1800, |_| panic!("confirm inside")).is_none());
    assert_eq!(e.calls(), 2);
}

/// An unreadable login file is no changed login: the 401 stays.
#[test]
fn an_unreadable_login_never_clears_a_401() {
    let (_t, store, a) = store_with_one();
    claude_login(&store, "one", "synthetic-a1");
    let e = Endpoint::new();
    e.answer(Err(usage::Failure::http(401, 0)));
    usage::cached_with(&store, &a, 1000, e.fetch()).unwrap();
    let login = store
        .profile(Provider::Claude, "one")
        .unwrap()
        .join(Provider::Claude.auth_file());
    std::fs::write(&login, b"not json").unwrap();
    let row = usage::cached_with(&store, &a, 1001, |_| panic!("backoff")).unwrap();
    assert_eq!(row.http_status, Some(401));
}

/// Pins of the re-login and Retry-After bookkeeping.
#[test]
fn relogin_and_retry_after_bookkeeping() {
    // N7: any later failure ends a re-login's floor exemption.
    let changed = Cached {
        login_changed: true,
        ..Default::default()
    };
    let failed = usage::updated(changed, Err(usage::Failure::new("network")), 1000);
    assert!(!failed.login_changed);

    // N9: an adopted 429 keeps the longer of the two usage waits.
    let t = tempfile::tempdir().unwrap();
    let store = aliased_store(t.path());
    let write = |label: &str, c: &Cached| {
        let path = store
            .profile(Provider::Claude, label)
            .unwrap()
            .join("usage-cache.json");
        aswap::store::json_write(&path, c).unwrap();
    };
    let mut own = weekly(10.0, Some(90_000), 1000);
    own.last_attempt = 1000;
    own.next_poll_at = 1180;
    own.usage_retry_until = 9000;
    write("alias", &own);
    let mut sibling = rate_limited(10.0, 90_000);
    sibling.last_attempt = 1500;
    sibling.next_poll_at = 5000;
    sibling.usage_retry_until = 5000;
    write("first", &sibling);
    let row = usage::cached_with(&store, &account("alias"), 1600, |_| panic!("polled")).unwrap();
    assert_eq!(row.usage_retry_until, 9000);

    // N12: a changed login cleared during a usage wait shows the 429.
    let (_t, store, a) = store_with_one();
    claude_login(&store, "one", "synthetic-a1");
    let e = Endpoint::new();
    e.answer(Err(usage::Failure::http(401, 0)))
        .answer(Err(usage::Failure::http(429, 3000)));
    usage::cached_with(&store, &a, 1000, e.fetch()).unwrap();
    usage::cached_with(&store, &a, 1400, e.fetch()).unwrap();
    claude_login(&store, "one", "synthetic-a2");
    let row = usage::cached_with(&store, &a, 1500, |_| panic!("Retry-After")).unwrap();
    assert_eq!(row.error.as_deref(), Some("http-429"));
    assert_eq!(row.http_status, Some(429));
}
