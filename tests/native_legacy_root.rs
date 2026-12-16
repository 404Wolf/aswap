//! A legacy root beside a separate Agy store, declared free of pre-Agy
//! binaries (`legacy_fence = false` / `ASWAP_AGY_LEGACY_FENCE=off`).
//!
//! The deployment this models: every aswap on the host is the native build,
//! Agy accounts live in their own store, and the shared Claude/Codex root
//! already carries the `legacy-compatibility` marker from earlier fenced
//! invocations. With the fence on (the default) nothing refreshes Claude or
//! Codex there; turning it off must bring back exactly one refresher per
//! login, hand the new token to running sessions, and leave every handle
//! that was opened fenced (an older process still running) unable to rotate.
use aswap::{
    coordination, health,
    provider::{self, Provider},
    refresh,
    shared::View,
    store::{self, Account, Store, StoreView},
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    },
};

const VIEWS: usize = 8;

fn env(t: &Path) -> Vec<(&'static str, PathBuf)> {
    vec![
        ("HOME", t.to_path_buf()),
        ("XDG_DATA_HOME", t.join("data")),
        ("XDG_CONFIG_HOME", t.join("config")),
        ("XDG_RUNTIME_DIR", t.join("run")),
        ("CLAUDE_CONFIG_DIR", t.join("claude")),
        ("CODEX_HOME", t.join("codex")),
        ("ASWAP_AGY_HOME", t.join("agy-data/aswap")),
        ("ASWAP_AGY_PRIVATE_ROOT", t.join("agy-private")),
    ]
}

fn child(name: &str) {
    let t = tempfile::tempdir().unwrap();
    fs::create_dir_all(t.path().join("run")).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .envs(env(t.path()))
        .env("ASWAP_NATIVE_ROOT_CHILD", name)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn in_child(name: &str) -> bool {
    std::env::var("ASWAP_NATIVE_ROOT_CHILD").as_deref() == Ok(name)
}

fn set_fence(value: Option<&str>) {
    // Only ever called from a single-threaded child, before any thread starts.
    unsafe {
        match value {
            Some(v) => std::env::set_var("ASWAP_AGY_LEGACY_FENCE", v),
            None => std::env::remove_var("ASWAP_AGY_LEGACY_FENCE"),
        }
    }
}

fn claude(access: &str, refresh: &str, expires_ms: u64) -> Value {
    json!({"claudeAiOauth":{"accessToken":access,"refreshToken":refresh,"expiresAt":expires_ms,"scopes":["user:profile","user:inference"],"subscriptionType":"max"}})
}

/// Two Claude logins on a refresh owner whose root a fenced (default)
/// invocation has already marked, as on the deployed host.
fn marked_owner_root() -> (Store, Account, Account) {
    set_fence(None);
    let fenced = StoreView::from_env().unwrap().legacy().unwrap();
    assert!(fenced.legacy_compatibility());
    assert!(fenced.root.join("legacy-compatibility").is_file());
    let home = Provider::Claude.current_home().unwrap();
    let mut accounts = Vec::new();
    for label in ["one", "two"] {
        store::json_write(
            &home.join(".credentials.json"),
            &claude(
                &format!("synthetic-{label}-access"),
                &format!("synthetic-{label}-refresh"),
                4070908800000,
            ),
        )
        .unwrap();
        store::json_write(
            &home.join(".claude.json"),
            &json!({"oauthAccount":{"accountUuid":format!("synthetic-{label}")}}),
        )
        .unwrap();
        accounts.push(provider::add(&fenced, Provider::Claude, label).unwrap());
    }
    coordination::owner(&fenced).unwrap();
    let two = accounts.pop().unwrap();
    let one = accounts.pop().unwrap();
    (fenced, one, two)
}

fn profile_auth(store: &Store, account: &Account) -> Value {
    store::json_read(
        &store
            .profile(account.provider, &account.label)
            .unwrap()
            .join(account.provider.auth_file()),
    )
    .unwrap()
}

fn expire(store: &Store, account: &Account, at: u64) {
    let path = store
        .profile(account.provider, &account.label)
        .unwrap()
        .join(account.provider.auth_file());
    let mut auth = profile_auth(store, account);
    auth["claudeAiOauth"]["expiresAt"] = json!((at - 60) * 1000);
    store::json_write(&path, &auth).unwrap();
}

fn problems(report: &health::Report) -> Vec<(&str, &'static str, Option<u16>)> {
    report
        .problems
        .iter()
        .map(|p| (p.label.as_str(), p.problem, p.http_status))
        .collect()
}

#[test]
fn an_unfenced_owner_refreshes_once_and_hands_out_to_live_sessions() {
    child("unfenced_owner_child");
}

#[test]
fn unfenced_owner_child() {
    if !in_child("unfenced_owner_child") {
        return;
    }
    let (fenced, one, two) = marked_owner_root();
    let at = aswap::now();
    expire(&fenced, &one, at);

    // Sessions started by the fenced build: each registers its lease and
    // launch view, as `aswap run` does, and keeps running throughout.
    let mut runs = (0..VIEWS)
        .map(|_| {
            let lease = fenced.lease(&one).unwrap();
            let view = View::prepare(&fenced, &one).unwrap();
            lease.view(&view.path).unwrap();
            (lease, view)
        })
        .collect::<Vec<_>>();
    let inodes: Vec<u64> = runs
        .iter()
        .map(|(_, v)| {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&v.path).unwrap().ino()
        })
        .collect();

    // The defect: on the fenced root the owner never calls the token
    // endpoint, and health says why.
    {
        let _lock = fenced.lock().unwrap();
        assert!(
            !refresh::refresh_with(&fenced, &one, at, false, |_, _| panic!(
                "a fenced root must never refresh"
            ))
            .unwrap()
        );
    }
    let report = health::check(&fenced, None, at).unwrap();
    assert!(!report.healthy);
    assert!(!report.refresh_enabled);
    assert_eq!(
        problems(&report),
        [
            ("*", "refresh-disabled-by-legacy-fence", None),
            ("one", "access-token-expired", None)
        ]
    );

    // The fix: the native-only declaration. The marker stays (it keeps any
    // still-running fenced process fenced) and is ignored here.
    set_fence(Some("off"));
    let view = StoreView::from_env().unwrap();
    assert!(!view.legacy_fenced());
    let native = view.legacy().unwrap();
    assert!(!native.legacy_compatibility());
    assert!(native.root.join("legacy-compatibility").is_file());
    assert!(
        fenced.legacy_compatibility(),
        "an open fenced handle stays fenced"
    );
    // Agy stays in its own store.
    assert_eq!(
        native.command(Provider::Agy, &native.root).err().unwrap().0,
        "account provider is assigned to a different store"
    );

    // Every refresher on the host races for the one expired login: the
    // monitor and session handles opened native, plus handles opened fenced
    // before the switch. Exactly one token request may happen.
    let natives = 12;
    let fenced_threads = 4;
    let barrier = Arc::new(Barrier::new(natives + fenced_threads));
    let calls = Arc::new(AtomicUsize::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let mut threads = Vec::new();
    for i in 0..natives + fenced_threads {
        let (barrier, calls, active, one) =
            (barrier.clone(), calls.clone(), active.clone(), one.clone());
        let store = if i < natives {
            StoreView::from_env().unwrap().legacy().unwrap()
        } else {
            fenced.clone()
        };
        let is_fenced = i >= natives;
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            let _lock = store.lock().unwrap();
            refresh::refresh_with(&store, &one, at, false, |provider, body| {
                assert!(!is_fenced, "a fenced handle called the token endpoint");
                assert_eq!(provider, Provider::Claude);
                assert_eq!(body["refresh_token"], "synthetic-one-refresh");
                assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0, "two refreshes overlapped");
                calls.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(20));
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(json!({"access_token":"synthetic-one-renewed","refresh_token":"synthetic-one-rotated","expires_in":28800}))
            })
            .unwrap()
        }));
    }
    let rotations: usize = threads
        .into_iter()
        .map(|t| usize::from(t.join().unwrap()))
        .sum();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one token request");
    assert_eq!(rotations, 1, "exactly one rotation");

    // The profile holds the rotated login, renewed for its full lifetime.
    let saved = profile_auth(&native, &one);
    assert_eq!(
        saved["claudeAiOauth"]["accessToken"],
        "synthetic-one-renewed"
    );
    assert_eq!(
        saved["claudeAiOauth"]["refreshToken"],
        "synthetic-one-rotated"
    );
    assert_eq!(saved["claudeAiOauth"]["expiresAt"], (at + 28800) * 1000);
    // The other login was not due and was not touched.
    assert_eq!(
        profile_auth(&native, &two)["claudeAiOauth"]["accessToken"],
        "synthetic-two-access"
    );

    // Every running session already has the new access token, never the
    // refresh token, without a restart or a tick of its own.
    for ((_, view), inode) in runs.iter_mut().zip(&inodes) {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            fs::metadata(&view.path).unwrap().ino(),
            *inode,
            "view was recreated"
        );
        let launched: Value = store::json_read(&view.path.join(".credentials.json")).unwrap();
        assert_eq!(
            launched["claudeAiOauth"]["accessToken"],
            "synthetic-one-renewed"
        );
        assert_eq!(
            launched["claudeAiOauth"]["refreshToken"],
            refresh::OWNER_MANAGED
        );
        // The run's own next tick agrees with what it was handed.
        let path = view.path.join(".credentials.json");
        let before = fs::metadata(&path).unwrap().ino();
        view.sync(&native, &one).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().ino(),
            before,
            "sync rewrote a handed-out view"
        );
        assert!(!view.auth_changed(&native, &one));
    }

    let report = health::check(&native, None, at).unwrap();
    assert!(report.healthy, "{}", report.text());
    assert!(report.refresh_enabled);
    assert_eq!(report.role, "owner");

    // A fresh login is not refreshed again: still one request in total.
    {
        let _lock = native.lock().unwrap();
        assert!(
            !refresh::refresh_with(&native, &one, at + 1, false, |_, _| panic!(
                "a fresh login must not rotate"
            ))
            .unwrap()
        );
    }
}

#[test]
fn health_fails_loudly_on_401_and_403_without_printing_tokens() {
    child("health_child");
}

#[test]
fn health_child() {
    if !in_child("health_child") {
        return;
    }
    let (_fenced, one, two) = marked_owner_root();
    set_fence(Some("off"));
    let native = StoreView::from_env().unwrap().legacy().unwrap();
    let bin = env!("CARGO_BIN_EXE_aswap");
    let run = || {
        let out = Command::new(bin)
            .args(["--json", "health"])
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !text.contains("synthetic-"),
            "health printed a credential: {text}"
        );
        (
            out.status.code(),
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        )
    };
    let (code, value) = run();
    assert_eq!(code, Some(0), "{value}");
    assert_eq!(value["healthy"], true);
    assert_eq!(value["refresh_enabled"], true);

    for (account, status, error) in [(&one, 401, "http-401"), (&two, 403, "refresh-http-403")] {
        let cache = native
            .profile(account.provider, &account.label)
            .unwrap()
            .join("usage-cache.json");
        store::json_write(
            &cache,
            &json!({"http_status":status,"error":error,"failures":1,"last_attempt":1,"next_poll_at":1}),
        )
        .unwrap();
        let (code, value) = run();
        assert_eq!(code, Some(1), "{value}");
        assert_eq!(value["healthy"], false);
        let found = value["problems"].as_array().unwrap().iter().any(|p| {
            p["label"] == account.label.as_str()
                && p["problem"] == "auth-rejected"
                && p["http_status"] == status
        });
        assert!(found, "{value}");
        fs::remove_file(cache).unwrap();
    }

    // A revoked refresh token is a refusal too; so is a failing refresh.
    let profile = native.profile(one.provider, &one.label).unwrap();
    store::json_write(
        &profile.join("usage-cache.json"),
        &json!({"error":"refresh-invalid-grant","http_status":400}),
    )
    .unwrap();
    let report = health::check(&native, None, aswap::now()).unwrap();
    assert_eq!(problems(&report), [("one", "auth-rejected", None)]);
    fs::remove_file(profile.join("usage-cache.json")).unwrap();

    // One failed refresh is a blip, even on the scheduled (unforced)
    // attempt near expiry; a second in a row is a problem.
    let now = aswap::now();
    let near = (now + 600) * 1000;
    let mut auth = profile_auth(&native, &one);
    auth["claudeAiOauth"]["expiresAt"] = json!(near);
    store::json_write(&profile.join(".credentials.json"), &auth).unwrap();
    let fail = |at, force| {
        let _lock = native.lock().unwrap();
        refresh::refresh_with(&native, &one, at, force, |_, _| {
            Err(aswap::usage::Failure {
                kind: "network",
                status: None,
                retry_after: 0,
            })
        })
        .unwrap_err();
    };
    fail(now, false);
    let report = health::check(&native, None, now).unwrap();
    assert!(report.healthy, "{}", report.text());
    fail(now + 300, true);
    let report = health::check(&native, None, now + 300).unwrap();
    assert_eq!(problems(&report), [("one", "refresh-failing", None)]);
    let succeed = {
        let _lock = native.lock().unwrap();
        refresh::refresh_with(&native, &one, now + 400, true, |_, _| {
            Ok(json!({"access_token":"synthetic-one-new","refresh_token":"synthetic-one-rotated","expires_in":28800}))
        })
        .unwrap()
    };
    assert!(succeed);
    assert!(health::check(&native, None, now + 400).unwrap().healthy);

    // The owner's profile must keep its real refresh token.
    let mut auth = profile_auth(&native, &one);
    auth["claudeAiOauth"]["refreshToken"] = json!(refresh::OWNER_MANAGED);
    store::json_write(&profile.join(".credentials.json"), &auth).unwrap();
    let report = health::check(&native, None, aswap::now()).unwrap();
    assert_eq!(problems(&report), [("one", "no-refresh-token", None)]);

    // The default (fenced) view of the same root reports the fence as well.
    set_fence(None);
    let out = Command::new(bin)
        .args(["health", "claude"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("refresh-disabled-by-legacy-fence"), "{text}");
    assert!(!text.contains("synthetic-"));
}

#[test]
fn the_declaration_is_validated_and_config_matches_the_environment() {
    child("declaration_child");
}

#[test]
fn declaration_child() {
    if !in_child("declaration_child") {
        return;
    }
    let bin = env!("CARGO_BIN_EXE_aswap");
    let stderr = |cmd: &mut Command| {
        let out = cmd.output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    // Rejected values never fall back to either mode.
    let (ok, err) = stderr(
        Command::new(bin)
            .args(["list"])
            .env("ASWAP_AGY_LEGACY_FENCE", "maybe"),
    );
    assert!(!ok);
    assert!(
        err.contains("ASWAP_AGY_LEGACY_FENCE must be on or off"),
        "{err}"
    );
    // Without a separate Agy store there is nothing to declare: the
    // variable alone (a child that dropped ASWAP_AGY_HOME) opens standalone,
    // while the setting in config.toml without a root is refused.
    let (ok, err) = stderr(
        Command::new(bin)
            .args(["list"])
            .env_remove("ASWAP_AGY_HOME")
            .env_remove("ASWAP_AGY_PRIVATE_ROOT")
            .env("ASWAP_AGY_LEGACY_FENCE", "off"),
    );
    assert!(ok, "{err}");
    let config_dir = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap()).join("aswap");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.toml"),
        "[stores.agy]\nlegacy_fence = false\n",
    )
    .unwrap();
    let (ok, err) = stderr(
        Command::new(bin)
            .args(["list"])
            .env_remove("ASWAP_AGY_HOME")
            .env_remove("ASWAP_AGY_PRIVATE_ROOT"),
    );
    assert!(!ok);
    assert!(
        err.contains("legacy_fence requires a separate agy store root"),
        "{err}"
    );
    fs::remove_file(config_dir.join("config.toml")).unwrap();

    // `[stores.agy] legacy_fence = false` is the same declaration, and the
    // environment overrides it either way.
    let (fenced, _, _) = marked_owner_root();
    let config = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap()).join("aswap");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        "[stores.agy]\nlegacy_fence = false\n",
    )
    .unwrap();
    let health = |fence: Option<&str>| {
        let mut cmd = Command::new(bin);
        cmd.args(["--json", "health"]);
        if let Some(f) = fence {
            cmd.env("ASWAP_AGY_LEGACY_FENCE", f);
        }
        let out = cmd.output().unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["refresh_enabled"].clone()
    };
    assert_eq!(health(None), true);
    assert_eq!(health(Some("on")), false);
    fs::write(
        config.join("config.toml"),
        "[stores.agy]\nlegacy_fence = true\n",
    )
    .unwrap();
    assert_eq!(health(None), false);
    assert_eq!(health(Some("0")), true);
    // A fenced view still refuses live activation on the marked root.
    let (ok, err) = stderr(Command::new(bin).args(["switch", "claude", "one", "--activate-live"]));
    assert!(!ok);
    assert!(err.contains("disables live activation"), "{err}");
    drop(fenced);
}
