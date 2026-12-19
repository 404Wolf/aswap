use aswap::{
    provider::Provider,
    store::{Account, Store},
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn make_store_with_claude_account(root: &Path, label: &str) -> Store {
    let store = Store::open(root.join("data/aswap")).unwrap();
    let account = Account {
        provider: Provider::Claude,
        label: label.into(),
    };
    let mut state = store.load().unwrap();
    state.accounts.push(account.clone());
    state.active.insert(Provider::Claude, label.into());
    store.save(&state).unwrap();
    let profile = store.profile(Provider::Claude, label).unwrap();
    aswap::store::json_write(
        &profile.join(Provider::Claude.auth_file()),
        &json!({
            "claudeAiOauth": {
                "accessToken": "synthetic-access-token-secret",
                "refreshToken": "synthetic-refresh-token-secret",
                "expiresAt": 4_102_444_800_000u64,
                "subscriptionType": "max"
            }
        }),
    )
    .unwrap();
    aswap::store::json_write(
        &profile.join(".claude.json"),
        &json!({
            "oauthAccount": {
                "accountUuid": "00000000-0000-4000-8000-000000000001",
                "organizationUuid": "00000000-0000-4000-8000-000000000002",
                "emailAddress": "synthetic@example.com"
            }
        }),
    )
    .unwrap();
    store
}

fn find_sh() -> std::path::PathBuf {
    let path = std::env::var_os("PATH").unwrap();
    std::env::split_paths(&path)
        .map(|dir| dir.join("sh"))
        .find(|p| p.is_file())
        .unwrap()
}

fn run_aswap(root: &Path, claude_bin: &Path, args: &[&str]) -> std::process::Output {
    let path = std::env::var_os("PATH").unwrap();
    Command::new(env!("CARGO_BIN_EXE_aswap"))
        .args(args)
        .env_clear()
        .env("PATH", path)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("ASWAP_CLAUDE_BIN", claude_bin)
        .output()
        .unwrap()
}

#[test]
fn claude_usage_refresh_and_list_json_via_cli_structured_stream() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _store = make_store_with_claude_account(root, "primary");

    fs::create_dir_all(root.join("config/aswap")).unwrap();
    fs::write(
        root.join("config/aswap/config.toml"),
        "[polling]\ninterval_seconds = 1800\n",
    )
    .unwrap();

    let sh = find_sh();
    let fake_claude = root.join("synthetic-claude");
    fs::write(
        &fake_claude,
        format!(
            "#!{}\nset -eu\n\
             # Confirm access-only sandbox: refreshToken must never be present.\n\
             if grep -q 'synthetic-refresh-token-secret' \"$CLAUDE_CONFIG_DIR/.credentials.json\"; then\n\
               echo 'refresh token leaked into sandbox' >&2\n\
               exit 99\n\
             fi\n\
             printf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"claude_code_version\":\"2.1.337\"}}'\n\
             printf '%s\\n' '{{\"type\":\"assistant\",\"local_command_run\":{{\"command\":\"usage\",\"args\":\"\"}},\"usage_report\":{{\"session\":{{\"total_cost_usd\":0}},\"rate_limits\":{{\"limits\":[{{\"kind\":\"session\",\"group\":\"session\",\"percent\":20,\"resets_at\":\"2099-01-01T05:00:00Z\",\"scope\":null,\"severity\":\"normal\",\"is_active\":false}},{{\"kind\":\"weekly_all\",\"group\":\"weekly\",\"percent\":75,\"resets_at\":\"2099-01-05T14:00:00Z\",\"scope\":null,\"severity\":\"warning\",\"is_active\":true}},{{\"kind\":\"weekly_scoped\",\"group\":\"weekly\",\"percent\":40,\"resets_at\":\"2099-01-05T14:00:00Z\",\"scope\":{{\"model\":{{\"display_name\":\"Fable\"}},\"surface\":null}},\"severity\":\"normal\",\"is_active\":false}}],\"extra_usage\":{{\"is_enabled\":false}}}}}}}}'\n\
             printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"num_turns\":0,\"local_command\":\"usage\",\"result\":\"ok\"}}'\n",
            sh.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o700)).unwrap();

    let out = run_aswap(
        root,
        &fake_claude,
        &[
            "usage",
            "claude",
            "--account",
            "primary",
            "--refresh",
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let row = &json["accounts"][0];
    assert_eq!(row["provider"], "claude");
    assert_eq!(row["label"], "primary");
    assert_eq!(row["usage_status"], "ok");
    assert_eq!(row["usage_reason"], "fresh");
    assert_eq!(row["remaining_percent"], 25.0);
    assert!(row["usage_error"].is_null());
    let fetched_at = row["fetched_at"].as_u64().unwrap();
    assert_eq!(row["next_poll_at"].as_u64().unwrap(), fetched_at + 1800);

    let windows = row["usage"]["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 3);
    assert_eq!(windows[0]["name"], "five_hour");
    assert_eq!(windows[0]["used_percent"], 20.0);
    assert_eq!(windows[0]["duration_minutes"], 300);
    assert_eq!(windows[1]["name"], "seven_day");
    assert_eq!(windows[1]["used_percent"], 75.0);
    assert_eq!(windows[1]["duration_minutes"], 10080);
    assert_eq!(windows[2]["name"], "seven_day_fable");
    assert_eq!(windows[2]["used_percent"], 40.0);

    // `aswap list --json` reads the exact cached schema without invoking the CLI.
    let list_out = run_aswap(root, &root.join("nonexistent-claude"), &["list", "--json"]);
    assert!(list_out.status.success());
    let list_json: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    let list_row = &list_json["accounts"][0];
    assert_eq!(list_row["provider"], "claude");
    assert_eq!(list_row["label"], "primary");
    assert_eq!(list_row["remaining_percent"], 25.0);
    assert_eq!(list_row["usage_reason"], "fresh");
    assert_eq!(list_row["usage_status"], "ok");
    assert!(!String::from_utf8_lossy(&list_out.stdout).contains("synthetic-access-token-secret"));
    assert!(!String::from_utf8_lossy(&list_out.stdout).contains("synthetic-refresh-token-secret"));
}

#[test]
fn claude_usage_cli_handles_rate_limit_401_missing_binary_and_text_fallback() {
    let sh = find_sh();

    // 1. Rate-limited 429 with Retry-After in sandbox debug log.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _store = make_store_with_claude_account(root, "limited");
        let fake = root.join("fake-429");
        fs::write(
            &fake,
            format!(
                "#!{}\nset -eu\n\
                 dbg=''\n\
                 while [ \"$#\" -gt 0 ]; do\n\
                   if [ \"$1\" = '--debug-file' ]; then dbg=\"$2\"; shift 2; else shift; fi\n\
                 done\n\
                 printf '%s\\n' '2026-12-11T04:00:00Z [DEBUG] fetchUtilization: 429 remembered for this bearer; not asking again for 3600s' > \"$dbg\"\n\
                 printf '%s\\n' '2026-12-11T04:00:00Z [ERROR] Failed to load usage data: Request failed with status code 429 synthetic-secret-body' >> \"$dbg\"\n\
                 printf '%s\\n' '{{\"type\":\"assistant\",\"usage_report\":{{\"rate_limits\":null}}}}'\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"num_turns\":0,\"result\":\"You are currently using your subscription\"}}'\n",
                sh.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();

        let out = run_aswap(
            root,
            &fake,
            &[
                "usage",
                "claude",
                "--account",
                "limited",
                "--refresh",
                "--json",
            ],
        );
        assert!(out.status.success());
        let raw = String::from_utf8_lossy(&out.stdout);
        assert!(
            !raw.contains("synthetic-secret-body"),
            "debug log leaked: {raw}"
        );
        let row = &serde_json::from_str::<Value>(&raw).unwrap()["accounts"][0];
        assert_eq!(row["usage_status"], "backoff");
        assert_eq!(row["http_status"], 429);
        assert_eq!(row["retry_after_seconds"], 3600);
        assert_eq!(row["usage_error"]["class"], "rate-limited");
    }

    // 2. Expired / 401 auth via debug log.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _store = make_store_with_claude_account(root, "expired");
        let fake = root.join("fake-401");
        fs::write(
            &fake,
            format!(
                "#!{}\nset -eu\n\
                 dbg=''\n\
                 while [ \"$#\" -gt 0 ]; do\n\
                   if [ \"$1\" = '--debug-file' ]; then dbg=\"$2\"; shift 2; else shift; fi\n\
                 done\n\
                 printf '%s\\n' '2026-12-11T04:00:00Z [ERROR] Failed to fetch oauth profile from OAuth token: [REDACTED] Request failed with status code 401' > \"$dbg\"\n\
                 printf '%s\\n' '2026-12-11T04:00:00Z [ERROR] Failed to load usage data: Request failed with status code 429' >> \"$dbg\"\n\
                 printf '%s\\n' '{{\"type\":\"assistant\",\"usage_report\":{{\"rate_limits\":null}}}}'\n",
                sh.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();

        let out = run_aswap(
            root,
            &fake,
            &[
                "usage",
                "claude",
                "--account",
                "expired",
                "--refresh",
                "--json",
            ],
        );
        assert!(out.status.success());
        let row = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["accounts"][0];
        assert_eq!(row["http_status"], 401);
        assert_eq!(row["usage_error"]["class"], "expired-or-invalid-token");
    }

    // 3. Missing CLI binary reports structured claude-cli-start-failed.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _store = make_store_with_claude_account(root, "missing");
        let out = run_aswap(
            root,
            &root.join("does-not-exist-claude"),
            &[
                "usage",
                "claude",
                "--account",
                "missing",
                "--refresh",
                "--json",
            ],
        );
        assert!(out.status.success());
        let row = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["accounts"][0];
        assert_eq!(row["usage_error"]["class"], "claude-cli-start-failed");
        assert_eq!(row["usage_error"]["source"], "claude-cli");
    }

    // 4. Plain / ANSI text fallback output from older Claude CLI builds.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _store = make_store_with_claude_account(root, "text");
        let fake = root.join("fake-text");
        fs::write(
            &fake,
            format!(
                "#!{}\nset -eu\n\
                 printf '\\033[1mCurrent session:\\033[0m 100%% used · resets in 2h 15m\\n'\n\
                 printf 'Current week (all models): 62%% used · resets 2099-01-05T14:00:00Z\\n'\n",
                sh.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();

        let out = run_aswap(
            root,
            &fake,
            &[
                "usage",
                "claude",
                "--account",
                "text",
                "--refresh",
                "--json",
            ],
        );
        assert!(out.status.success());
        let row = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["accounts"][0];
        assert_eq!(row["usage_reason"], "fresh");
        assert_eq!(row["remaining_percent"], 0.0);
        assert_eq!(row["usage"]["windows"][0]["name"], "five_hour");
        assert_eq!(row["usage"]["windows"][0]["used_percent"], 100.0);
        assert_eq!(row["usage"]["windows"][1]["name"], "seven_day");
        assert_eq!(row["usage"]["windows"][1]["used_percent"], 62.0);
    }
}
