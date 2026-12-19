//! MCP server OAuth belongs to the user, not to an account: it survives account
//! switches, native writes in a launch view merge back instead of being
//! overwritten, and MCP refresh tokens stay in the view.
use aswap::{
    provider::{self, Provider},
    shared::View,
    store::{self, Store},
};
use serde_json::{Value, json};
use std::process::Command;
#[test]
fn mcp_oauth_is_shared_across_views_and_accounts() {
    let t = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "mcp_child", "--nocapture"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", t.path())
        .env("XDG_DATA_HOME", t.path().join("data"))
        .env("CLAUDE_CONFIG_DIR", t.path().join("claude"))
        .env("CODEX_HOME", t.path().join("codex"))
        .env("ASWAP_MCP_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
fn auth(view: &View) -> Value {
    store::json_read(&view.path.join(".credentials.json")).unwrap()
}
fn edit(view: &View, change: impl FnOnce(&mut Value)) {
    let mut value = auth(view);
    change(&mut value);
    store::json_write(&view.path.join(".credentials.json"), &value).unwrap();
}
#[test]
fn mcp_child() {
    if std::env::var("ASWAP_MCP_CHILD").as_deref() != Ok("1") {
        return;
    }
    let store = Store::from_env().unwrap();
    let home = Provider::Claude.current_home().unwrap();
    let mut accounts = Vec::new();
    for (name, token) in [("one", "synthetic-first"), ("two", "synthetic-second")] {
        store::json_write(
            &home.join(".credentials.json"),
            &json!({"claudeAiOauth":{"accessToken":token,"refreshToken":"synthetic-account-refresh"}}),
        )
        .unwrap();
        accounts.push(provider::add(&store, Provider::Claude, name).unwrap());
    }
    // A copy left in a profile by an earlier release seeds the shared record.
    let profile = store
        .profile(Provider::Claude, "one")
        .unwrap()
        .join(".credentials.json");
    let mut legacy: Value = store::json_read(&profile).unwrap();
    legacy["mcpOAuth"] =
        json!({"legacy|1":{"serverName":"legacy","accessToken":"synthetic-legacy","expiresAt":5}});
    store::json_write(&profile, &legacy).unwrap();

    let mut a = View::prepare(&store, &accounts[0]).unwrap();
    let mut b = View::prepare(&store, &accounts[1]).unwrap();
    assert_eq!(
        auth(&b)["mcpOAuth"]["legacy|1"]["accessToken"],
        "synthetic-legacy"
    );

    // A login in view a: the client registration lands before the browser
    // callback and must survive the periodic sync, then the tokens follow.
    edit(&a, |v| {
        v["mcpOAuth"]["linear|1"] = json!({"serverName":"linear","clientId":"synthetic-client"})
    });
    a.sync(&store, &accounts[0]).unwrap();
    assert_eq!(
        auth(&a)["mcpOAuth"]["linear|1"]["clientId"],
        "synthetic-client"
    );
    edit(&a, |v| {
        let entry = &mut v["mcpOAuth"]["linear|1"];
        entry["accessToken"] = json!("synthetic-access");
        entry["refreshToken"] = json!("synthetic-mcp-refresh");
    });
    a.sync(&store, &accounts[0]).unwrap();
    let after = auth(&a);
    assert_eq!(
        after["mcpOAuth"]["linear|1"]["refreshToken"],
        "synthetic-mcp-refresh"
    );
    assert_eq!(
        after["claudeAiOauth"]["refreshToken"],
        "aswap-owner-managed"
    );

    // A session on the other account receives it, and its rotation flows back.
    b.sync(&store, &accounts[1]).unwrap();
    assert_eq!(
        auth(&b)["mcpOAuth"]["linear|1"]["accessToken"],
        "synthetic-access"
    );
    edit(&b, |v| {
        v["mcpOAuth"]["linear|1"]["accessToken"] = json!("synthetic-rotated")
    });
    b.sync(&store, &accounts[1]).unwrap();
    a.sync(&store, &accounts[0]).unwrap();
    assert_eq!(
        auth(&a)["mcpOAuth"]["linear|1"]["accessToken"],
        "synthetic-rotated"
    );
    assert_eq!(
        auth(&a)["mcpOAuth"]["linear|1"]["clientId"],
        "synthetic-client"
    );

    // An account switch keeps MCP auth, and a removal in one view propagates.
    a.select(&store, &accounts[1]).unwrap();
    assert_eq!(auth(&a)["claudeAiOauth"]["accessToken"], "synthetic-second");
    assert_eq!(
        auth(&a)["mcpOAuth"]["linear|1"]["accessToken"],
        "synthetic-rotated"
    );
    edit(&b, |v| {
        v["mcpOAuth"].as_object_mut().unwrap().remove("legacy|1");
    });
    b.sync(&store, &accounts[1]).unwrap();
    a.sync(&store, &accounts[1]).unwrap();
    assert!(auth(&a)["mcpOAuth"].get("legacy|1").is_none());
    assert_eq!(
        auth(&a)["mcpOAuth"]["linear|1"]["accessToken"],
        "synthetic-rotated"
    );
}

fn run_isolated(test_name: &str, env_flag: &str) {
    let t = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", t.path())
        .env("XDG_DATA_HOME", t.path().join("data"))
        .env("CLAUDE_CONFIG_DIR", t.path().join("claude"))
        .env("CODEX_HOME", t.path().join("codex"))
        .env(env_flag, "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn lock_files_and_dangling_symlinks_are_never_copied_into_or_out_of_views() {
    run_isolated("locks_child", "ASWAP_MCP_LOCKS_CHILD");
}
#[test]
fn locks_child() {
    use std::{fs, os::unix::fs::symlink};
    if std::env::var("ASWAP_MCP_LOCKS_CHILD").as_deref() != Ok("1") {
        return;
    }
    let store = Store::from_env().unwrap();
    let home = Provider::Claude.current_home().unwrap();
    store::json_write(
        &home.join(".credentials.json"),
        &json!({"claudeAiOauth":{"accessToken":"synthetic-one","refreshToken":"synthetic-r1"}}),
    )
    .unwrap();
    let account = provider::add(&store, Provider::Claude, "one").unwrap();

    // Plant realistic Claude runtime lock files/dirs and a dangling symlink in ~/.claude.
    fs::create_dir_all(home.join(".storage-write.lock")).unwrap();
    fs::write(home.join(".storage-write"), b"").unwrap();
    fs::write(home.join("daemon.lock"), b"12345").unwrap();
    fs::write(home.join("scheduled_tasks.lock"), b"12345").unwrap();
    fs::write(home.join("history.jsonl.lock"), b"12345").unwrap();
    fs::write(home.join(".oauth_refresh.lock"), b"").unwrap();
    fs::write(home.join(".oauth_refresh.lock.owner"), b"12345").unwrap();
    fs::create_dir_all(home.join("mcp-refresh-plugin_hm_macro_1234.lock.lock")).unwrap();
    fs::write(home.join("mcp-refresh-plugin_hm_macro_1234.lock"), b"").unwrap();
    symlink(
        home.join("does-not-exist-target"),
        home.join("dangling.json"),
    )
    .unwrap();
    fs::write(home.join("normal-shared.json"), b"{}").unwrap();

    let mut view = View::prepare(&store, &account).unwrap();

    // None of the lock artifacts or dangling symlinks may appear in the view.
    for forbidden in [
        ".storage-write",
        ".storage-write.lock",
        "daemon.lock",
        "scheduled_tasks.lock",
        "history.jsonl.lock",
        ".oauth_refresh.lock",
        ".oauth_refresh.lock.owner",
        "mcp-refresh-plugin_hm_macro_1234.lock",
        "mcp-refresh-plugin_hm_macro_1234.lock.lock",
        "dangling.json",
    ] {
        assert!(
            fs::symlink_metadata(view.path.join(forbidden)).is_err(),
            "forbidden lock/dangling entry leaked into view: {forbidden}"
        );
    }
    assert!(
        fs::symlink_metadata(view.path.join("normal-shared.json"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Clear the locks from ~/.claude, then simulate Claude creating runtime locks
    // inside the view and verify sync() never leaks them back into ~/.claude.
    for name in [
        ".storage-write.lock",
        "daemon.lock",
        "mcp-refresh-plugin_hm_macro_1234.lock.lock",
    ] {
        let p = home.join(name);
        if p.is_dir() {
            fs::remove_dir_all(&p).unwrap();
        } else {
            let _ = fs::remove_file(&p);
        }
    }
    fs::write(view.path.join("daemon.lock"), b"999").unwrap();
    fs::create_dir_all(view.path.join("mcp-refresh-plugin_hm_macro_1234.lock.lock")).unwrap();
    view.sync(&store, &account).unwrap();
    assert!(fs::symlink_metadata(home.join("daemon.lock")).is_err());
    assert!(fs::symlink_metadata(home.join("mcp-refresh-plugin_hm_macro_1234.lock.lock")).is_err());

    // A legacy dangling .storage-write.lock symlink in an existing view is self-healed.
    symlink(
        home.join(".storage-write.lock"),
        view.path.join(".storage-write.lock"),
    )
    .unwrap();
    assert!(
        fs::symlink_metadata(view.path.join(".storage-write.lock"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    view.sync(&store, &account).unwrap();
    assert!(
        fs::symlink_metadata(view.path.join(".storage-write.lock")).is_err(),
        "dangling .storage-write.lock symlink was not self-healed"
    );

    // An active fresh .storage-write.lock directory (Claude mid-mutation) defers sync
    // without clobbering .credentials.json, and retries cleanly once released.
    fs::create_dir(view.path.join(".storage-write.lock")).unwrap();
    edit(&view, |v| {
        v["mcpOAuth"] = json!({"macro|1":{"serverName":"macro","accessToken":"synthetic-midwrite","expiresAt":9999}});
    });
    assert!(view.needs_sync(&store, &account));
    view.sync(&store, &account).unwrap();
    // Lock stayed intact and sync deferred; needs_sync remains true.
    assert!(view.path.join(".storage-write.lock").is_dir());
    assert!(view.needs_sync(&store, &account));
    assert_eq!(
        auth(&view)["mcpOAuth"]["macro|1"]["accessToken"],
        "synthetic-midwrite"
    );
    // Once Claude releases .storage-write.lock, the next sync merges cleanly.
    fs::remove_dir(view.path.join(".storage-write.lock")).unwrap();
    view.sync(&store, &account).unwrap();
    assert!(!view.needs_sync(&store, &account));
    let shared: Value = store::json_read(&store.mcp_auth(Provider::Claude)).unwrap();
    assert_eq!(shared["macro|1"]["accessToken"], "synthetic-midwrite");
}

#[test]
fn mcp_oauth_hand_out_reauth_recovery_home_adoption_and_clean_drop() {
    run_isolated("mcp_live_child", "ASWAP_MCP_LIVE_CHILD");
}
#[test]
fn mcp_live_child() {
    if std::env::var("ASWAP_MCP_LIVE_CHILD").as_deref() != Ok("1") {
        return;
    }
    let store = Store::from_env().unwrap();
    let home = Provider::Claude.current_home().unwrap();
    let mut accounts = Vec::new();
    for (name, token) in [("one", "synthetic-acc-one"), ("two", "synthetic-acc-two")] {
        store::json_write(
            &home.join(".credentials.json"),
            &json!({"claudeAiOauth":{"accessToken":token,"refreshToken":"synthetic-account-refresh"}}),
        )
        .unwrap();
        accounts.push(provider::add(&store, Provider::Claude, name).unwrap());
    }
    let (one, two) = (&accounts[0], &accounts[1]);

    // Register live leases + views across TWO different Claude accounts, just like `aswap run`.
    let lease_a = store.lease(one).unwrap();
    let mut a = View::prepare(&store, one).unwrap();
    lease_a.view(&a.path).unwrap();

    let lease_b = store.lease(two).unwrap();
    let mut b = View::prepare(&store, two).unwrap();
    lease_b.view(&b.path).unwrap();

    // 1. Login in View A immediately hands out to View B (different Claude account!)
    //    without waiting for B's sync tick, while preserving each account's claudeAiOauth.
    edit(&a, |v| {
        v["mcpOAuth"] = json!({
            "macro|1": {
                "serverName": "macro",
                "accessToken": "synthetic-t1",
                "refreshToken": "synthetic-r1",
                "expiresAt": 1000
            }
        });
    });
    assert!(a.needs_sync(&store, one));
    a.sync(&store, one).unwrap();
    assert!(!a.needs_sync(&store, one));
    // View B already has T1 immediately via hand_out_mcp, with account `two`'s Claude login!
    assert_eq!(
        auth(&b)["mcpOAuth"]["macro|1"]["accessToken"],
        "synthetic-t1"
    );
    assert_eq!(
        auth(&b)["claudeAiOauth"]["accessToken"],
        "synthetic-acc-two"
    );
    assert_eq!(
        auth(&a)["claudeAiOauth"]["accessToken"],
        "synthetic-acc-one"
    );
    // B's sync reconciles its baseline without rewriting.
    b.sync(&store, two).unwrap();
    assert!(!b.needs_sync(&store, two));

    // 2. Re-auth loop regression: View A wipes Macro tokens on invalid_grant,
    //    while View B (still at T1 baseline) re-authenticates to T3.
    //    T3 MUST win and propagate immediately to View A (never reverted to empty!).
    edit(&a, |v| {
        v["mcpOAuth"]["macro|1"] = json!({
            "serverName": "macro",
            "accessToken": "",
            "discoveryState": {"oauthMetadataFound": true}
        });
    });
    // Drop lease_b temporarily so A's wipe doesn't push to B before B's re-auth lands
    // (simulating the race where B re-authed concurrently before receiving A's wipe).
    drop(lease_b);
    a.sync(&store, one).unwrap();
    let shared_after_wipe: Value = store::json_read(&store.mcp_auth(Provider::Claude)).unwrap();
    assert_eq!(shared_after_wipe["macro|1"]["accessToken"], "");

    // Re-register lease_b and write B's brand-new re-auth T3.
    let lease_b = store.lease(two).unwrap();
    lease_b.view(&b.path).unwrap();
    edit(&b, |v| {
        v["mcpOAuth"]["macro|1"] = json!({
            "serverName": "macro",
            "accessToken": "synthetic-t3",
            "refreshToken": "synthetic-r3",
            "expiresAt": 5000,
            "clientId": "synthetic-c3"
        });
    });
    b.sync(&store, two).unwrap();
    // T3 won in the store AND was immediately handed out to View A!
    assert_eq!(
        auth(&b)["mcpOAuth"]["macro|1"]["accessToken"],
        "synthetic-t3"
    );
    assert_eq!(
        auth(&a)["mcpOAuth"]["macro|1"]["accessToken"],
        "synthetic-t3"
    );
    assert_eq!(auth(&a)["mcpOAuth"]["macro|1"]["clientId"], "synthetic-c3");
    assert_eq!(
        auth(&a)["claudeAiOauth"]["accessToken"],
        "synthetic-acc-one"
    );
    assert_eq!(
        auth(&b)["claudeAiOauth"]["accessToken"],
        "synthetic-acc-two"
    );

    // 3. Direct `claude mcp login` against ~/.claude/.credentials.json (newer mtime)
    //    is adopted read-only and propagated across views without mutating ~/.claude.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let home_creds = json!({
        "claudeAiOauth": {"accessToken": "synthetic-home-untouched", "refreshToken": "synthetic-home-r"},
        "mcpOAuth": {
            "macro|1": {
                "serverName": "macro",
                "accessToken": "synthetic-t4-from-home",
                "refreshToken": "synthetic-r4-from-home",
                "expiresAt": 9000
            }
        }
    });
    store::json_write(&home.join(".credentials.json"), &home_creds).unwrap();
    assert!(a.needs_sync(&store, one));
    a.sync(&store, one).unwrap();
    assert_eq!(
        auth(&a)["mcpOAuth"]["macro|1"]["accessToken"],
        "synthetic-t4-from-home"
    );
    assert_eq!(
        auth(&b)["mcpOAuth"]["macro|1"]["accessToken"],
        "synthetic-t4-from-home"
    );
    assert_eq!(
        store::json_read::<Value>(&home.join(".credentials.json")).unwrap(),
        home_creds
    );

    // 4. Clean View::drop removes stale .credentials.json copies from finished run-* folders
    //    while preserving any unsaved native Claude login.
    let a_creds = a.path.join(".credentials.json");
    assert!(a_creds.exists());
    drop(a);
    drop(lease_a);
    assert!(
        !a_creds.exists(),
        "cleanly dropped Claude view should not leave a stale .credentials.json copy"
    );

    // Unsaved native Claude login in View B is preserved on drop.
    let b_creds = b.path.join(".credentials.json");
    edit(&b, |v| {
        v["claudeAiOauth"]["refreshToken"] = json!("synthetic-real-native-refresh");
    });
    drop(b);
    drop(lease_b);
    assert!(
        b_creds.exists(),
        "a view carrying an unsaved native Claude login must keep .credentials.json on drop"
    );
}
