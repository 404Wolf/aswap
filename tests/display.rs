use aswap::{
    display::{self, Row},
    identity,
    provider::Provider,
    usage::{Cached, parse_claude, parse_codex},
};
use serde_json::json;

#[test]
fn agy_display_keeps_bucket_ids_and_explains_expired_access() {
    let c = Cached {
        error: Some("agy-usage-access-expired".into()),
        fetched_at: 1000,
        usage: aswap::usage::Usage {
            windows: [("gemini-5h", 300), ("3p-weekly", 10080)]
                .map(|(name, duration)| aswap::usage::Window {
                    name: name.to_owned(),
                    used_percent: 50.0,
                    duration_minutes: Some(duration),
                    resets_at: Some(2000),
                    codex_slot: None,
                })
                .into(),
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(c.diagnostic().unwrap()["class"], "agy-usage-access-expired");
    for compact in [false, true] {
        let rendered = display::render(
            &[Row {
                provider: "agy",
                label: "synthetic",
                active: true,
                reserved: false,
                identity: &identity::Identity::default(),
                duplicates: &[],
                cached: &c,
            }],
            compact,
            100,
            false,
            1000,
        );
        assert!(rendered.contains("gemini-5h"));
        assert!(rendered.contains("3p-weekly"));
        assert!(rendered.contains("Agy access token expired"));
        // Never remove/add (it deletes the profile): signing in again
        // inside a run of this profile saves the new login to it.
        assert!(rendered.contains(SIGN_IN_AGAIN), "{rendered}");
        assert!(!rendered.contains("aswap remove"), "{rendered}");
        assert!(rendered.contains("last known quota"));
    }
}

const SIGN_IN_AGAIN: &str =
    "sign in to agy again inside: aswap run agy --account synthetic (same Google account)";

/// A revoked agy grant is fixed by signing in again inside a run of the
/// profile, never by deleting the profile (remove/add).
#[test]
fn agy_revoked_login_asks_for_sign_in_in_a_run_not_remove_add() {
    let c = Cached {
        error: Some("agy-refresh-invalid-grant".into()),
        fetched_at: 1000,
        ..Default::default()
    };
    let rendered = display::render(
        &[Row {
            provider: "agy",
            label: "synthetic",
            active: false,
            reserved: false,
            identity: &identity::Identity::default(),
            duplicates: &[],
            cached: &c,
        }],
        false,
        100,
        false,
        1000,
    );
    assert!(
        rendered.contains("Agy login revoked (invalid_grant)"),
        "{rendered}"
    );
    assert!(rendered.contains(SIGN_IN_AGAIN), "{rendered}");
    assert!(!rendered.contains("aswap remove"), "{rendered}");
}

/// An idle account's access token ages out hourly; its refresh token still
/// works, so the row must not call it expired or ask for remove/add.
#[test]
fn agy_display_calls_aged_out_access_stale_without_readd() {
    let c = Cached {
        error: Some("agy-usage-access-stale".into()),
        fetched_at: 1000,
        usage: aswap::usage::Usage {
            windows: vec![aswap::usage::Window {
                name: "gemini-5h".into(),
                used_percent: 50.0,
                duration_minutes: Some(300),
                resets_at: Some(2000),
                codex_slot: None,
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(c.diagnostic().unwrap()["class"], "agy-usage-access-stale");
    for compact in [false, true] {
        let rendered = display::render(
            &[Row {
                provider: "agy",
                label: "synthetic",
                active: false,
                reserved: false,
                identity: &identity::Identity::default(),
                duplicates: &[],
                cached: &c,
            }],
            compact,
            100,
            false,
            1000 + 21 * 3600,
        );
        assert!(
            rendered.contains("renews on the next usage check or run"),
            "{rendered}"
        );
        assert!(!rendered.contains("expired"), "{rendered}");
        assert!(!rendered.contains("aswap remove"), "{rendered}");
        assert!(!rendered.contains("aswap add"), "{rendered}");
        assert!(rendered.contains("last known quota"), "{rendered}");
    }
}

fn fixture(compact: bool, width: usize, color: bool, stale: bool) -> String {
    let claude = identity::from_values(
        Provider::Claude,
        &json!({"claudeAiOauth":{"subscriptionType":"max"}}),
        &json!({"oauthAccount":{"emailAddress":"alice@example.com"}}),
    );
    let codex = identity::from_values(
        Provider::Codex,
        &json!({"email":"bob@example.com"}),
        &json!({}),
    );
    let unknown = identity::Identity::default();
    let claude_cache = Cached { usage: parse_claude(&json!({"five_hour":{"utilization":23.5,"resets_at":"1970-01-01T02:30:00Z"},"seven_day":{"utilization":99,"resets_at":"1970-01-03T00:00:00Z"}, "seven_day_opus":{"utilization":81,"resets_at":"1970-01-03T00:00:00Z"}})).unwrap(), fetched_at: 1000, ..Default::default() };
    let codex_cache = Cached { usage: parse_codex(&json!({"rateLimits":{"primary":{"usedPercent":10,"windowDurationMins":300,"resetsAt":9000}, "secondary":{"usedPercent":70,"windowDurationMins":10080,"resetsAt":172800}}})).unwrap(), fetched_at:1000, ..Default::default() };
    let empty = Cached::default();
    let duplicates = vec!["personal-copy".into()];
    display::render(
        &[
            Row {
                provider: "claude",
                label: "personal",
                active: true,
                reserved: false,
                identity: &claude,
                duplicates: &duplicates,
                cached: &claude_cache,
            },
            Row {
                provider: "codex",
                label: "work",
                active: false,
                reserved: false,
                identity: &codex,
                duplicates: &[],
                cached: &codex_cache,
            },
            Row {
                provider: "claude",
                label: "offline",
                active: false,
                reserved: false,
                identity: &unknown,
                duplicates: &[],
                cached: &empty,
            },
        ],
        compact,
        width,
        color,
        if stale { 9100 } else { 1000 },
    )
}
#[test]
fn rendering_snapshots() {
    for (name, compact, width, color, stale) in [
        ("status", false, 80, false, false),
        ("list", true, 80, false, false),
        ("narrow", false, 24, false, false),
        ("color", false, 80, true, false),
        ("stale", false, 80, false, true),
        ("stale-color", false, 80, true, true),
    ] {
        let rendered = fixture(compact, width, color, stale);
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/snapshots/{name}.txt"));
        if std::env::var_os("ASWAP_UPDATE_SNAPSHOTS").is_some() {
            std::fs::write(&path, &rendered).unwrap();
        }
        assert_eq!(
            rendered,
            std::fs::read_to_string(path).unwrap(),
            "snapshot: {name}"
        );
        if !color {
            assert!(!rendered.contains('\x1b'));
            assert!(rendered.lines().all(|line| line.chars().count() <= width));
        }
    }
}
#[test]
fn very_narrow_terminals_and_control_characters() {
    for width in 1..80 {
        assert!(
            fixture(false, width, false, false)
                .lines()
                .all(|s| s.chars().count() <= width)
        );
    }
    let id = identity::from_values(
        Provider::Claude,
        &json!({}),
        &json!({"oauthAccount":{"emailAddress":"alice\u{1b}[31m@example.com\nforged"}}),
    );
    let c = Cached::default();
    let rendered = display::render(
        &[Row {
            provider: "claude",
            label: "safe",
            active: false,
            reserved: false,
            identity: &id,
            duplicates: &[],
            cached: &c,
        }],
        true,
        80,
        false,
        1000,
    );
    assert!(!rendered.contains('\x1b'));
    assert!(!rendered.contains("\nforged"));
}

#[test]
fn unavailable_quota_explains_reason_and_retains_dimmed_last_known_bar() {
    let id = identity::Identity::default();
    let cache = Cached {
        usage: parse_claude(&json!({"five_hour":{"utilization":80}})).unwrap(),
        error: Some("http-429".into()),
        http_status: Some(429),
        retry_after: Some(120),
        next_poll_at: 1120,
        fetched_at: 1000,
        ..Default::default()
    };
    let rendered = display::render(
        &[Row {
            provider: "claude",
            label: "synthetic",
            active: true,
            reserved: false,
            identity: &id,
            duplicates: &[],
            cached: &cache,
        }],
        false,
        80,
        true,
        1000,
    );
    assert!(rendered.contains("HTTP 429 rate-limited"));
    assert!(rendered.contains("Retry-After 120s"));
    assert!(rendered.contains("retrying in 2m"));
    // The last-known bar stays, dimmed.
    assert!(rendered.contains("\x1b[2m███"));
    assert!(rendered.contains("80%"));
    assert!(rendered.contains("\x1b[2m"));
    assert!(!rendered.contains("????"));
}

#[test]
fn expired_window_is_last_known_even_when_recently_checked() {
    let id = identity::Identity::default();
    let cache = Cached {
        usage: parse_claude(&json!({"seven_day": {
            "utilization": 100, "resets_at": "1970-01-01T00:15:00Z"
        }}))
        .unwrap(),
        fetched_at: 990,
        ..Default::default()
    };
    let text = display::render(
        &[Row {
            provider: "claude",
            label: "example",
            active: true,
            reserved: false,
            identity: &id,
            duplicates: &[],
            cached: &cache,
        }],
        true,
        100,
        false,
        1000,
    );
    assert!(text.contains("weekly 100% used"));
    assert!(text.contains("last known quota; availability unknown"));
    assert!(text.contains("Default: example"));
    assert!(text.contains("running agents may use other accounts"));
}

#[test]
fn accounts_sort_by_next_future_window_with_unknown_last() {
    let id = identity::Identity::default();
    let later = Cached {
        fetched_at: 1000,
        usage: parse_claude(&json!({"seven_day": {
            "utilization": 80, "resets_at": "1970-01-03T00:00:00Z"
        }}))
        .unwrap(),
        ..Default::default()
    };
    let soon = Cached {
        fetched_at: 1000,
        usage: parse_claude(&json!({
            "five_hour": {"utilization": 30, "resets_at": "1970-01-01T02:30:00Z"},
            "seven_day": {"utilization": 90, "resets_at": "1970-01-04T00:00:00Z"}
        }))
        .unwrap(),
        ..Default::default()
    };
    let expired = Cached {
        fetched_at: 1000,
        usage: parse_claude(&json!({"seven_day": {
            "utilization": 100, "resets_at": "1970-01-01T00:01:00Z"
        }}))
        .unwrap(),
        ..Default::default()
    };
    for compact in [false, true] {
        let rows = [
            Row {
                provider: "claude",
                label: "expired-account",
                active: false,
                reserved: false,
                identity: &id,
                duplicates: &[],
                cached: &expired,
            },
            Row {
                provider: "claude",
                label: "later-account",
                active: true,
                reserved: false,
                identity: &id,
                duplicates: &[],
                cached: &later,
            },
            Row {
                provider: "claude",
                label: "soon-account",
                active: false,
                reserved: false,
                identity: &id,
                duplicates: &[],
                cached: &soon,
            },
        ];
        let text = display::render(&rows, compact, 120, false, 1000);
        assert!(text.find("○ soon-account").unwrap() < text.find("● later-account").unwrap());
        assert!(text.find("● later-account").unwrap() < text.find("○ expired-account").unwrap());
        assert!(text.contains("Next reset: session in 2h14m (Thu Jan 1, 02:30 UTC)"));
        assert!(text.contains("Next reset: unknown"));
    }
}

/// An agy quota read that failed for a reason of its own (the CLI timed
/// out, exited non-zero, ...) is named, not shown as a bare
/// "usage-unavailable" that hides which (incident: a selected profile
/// showed only "usage-unavailable" over its stale windows).
#[test]
fn agy_read_failures_are_named_not_usage_unavailable() {
    for kind in [
        "agy-usage-command-failed",
        "agy-usage-timeout",
        "agy-usage-start-failed",
        "agy-usage-process-failed",
        "agy-usage-output-failed",
        "agy-usage-setup-failed",
    ] {
        let c = Cached {
            error: Some(kind.into()),
            fetched_at: 1000,
            next_poll_at: 1240,
            ..Default::default()
        };
        assert_eq!(c.diagnostic().unwrap()["class"], kind);
        let rendered = display::render(
            &[Row {
                provider: "agy",
                label: "synthetic",
                active: true,
                reserved: false,
                identity: &identity::Identity::default(),
                duplicates: &[],
                cached: &c,
            }],
            false,
            100,
            false,
            1000,
        );
        assert!(
            rendered.contains(&format!("usage check failed ({kind}) · retrying in 4m")),
            "{rendered}"
        );
        assert!(!rendered.contains("aswap remove"), "{rendered}");
    }
}
