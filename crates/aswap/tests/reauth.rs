//! `aswap reauth`: a profile signs in again through the provider's own
//! login, run here as a fake CLI writing synthetic logins. Never a real
//! login.
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// `claude auth login` / `codex login`, faked: FAKE_LOGIN is `same`,
/// `other` (another account), `fail` (the login fails) or `keyring` (Codex
/// keeps the login outside its file store).
const FAKE: &str = r#"import json, os, pathlib, sys
args=sys.argv[1:]
log=pathlib.Path(os.environ['FAKE_LOG'])
with log.open('a') as f: f.write(json.dumps(args)+'\n')
if args[:1]==['-c']: args=args[2:]
mode=os.environ.get('FAKE_LOGIN','same')
if mode=='fail': sys.exit(1)
if mode=='sigint':
    import signal
    # Ctrl-C reaches the whole foreground group: aswap too.
    os.kill(os.getppid(), signal.SIGINT)
    import time; time.sleep(0.3)
account={'same':'1','other':'2'}.get(mode,'1')
if os.path.basename(sys.argv[0])=='claude':
    assert args==['auth','login'], args
    d=pathlib.Path(os.environ['CLAUDE_CONFIG_DIR'])
    oauth={'accessToken':'synthetic-reauth-access','refreshToken':'synthetic-reauth-refresh',
        'expiresAt':4000000000000}
    if mode=='norefresh': del oauth['refreshToken']
    (d/'.credentials.json').write_text(json.dumps({'claudeAiOauth':oauth}))
    cfg=json.loads((d/'.claude.json').read_text())
    cfg['oauthAccount']={'accountUuid':'synthetic-account-'+account,'organizationUuid':'synthetic-org'}
    (d/'.claude.json').write_text(json.dumps(cfg))
else:
    assert args==['login'], args
    if mode=='keyring': sys.exit(0)
    import base64
    claims={'https://api.openai.com/auth':{'chatgpt_account_id':'synthetic-workspace',
        'chatgpt_account_user_id':'synthetic-member-'+account}}
    jwt='synthetic.'+base64.urlsafe_b64encode(json.dumps(claims).encode()).decode().rstrip('=')+'.synthetic'
    d=pathlib.Path(os.environ['CODEX_HOME'])
    (d/'auth.json').write_text(json.dumps({'tokens':{'account_id':'synthetic-workspace',
        'access_token':jwt,'refresh_token':'synthetic-reauth-refresh'}}))
"#;

struct Sandbox {
    temp: tempfile::TempDir,
}
impl Sandbox {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|p| p.join("python3"))
            .find(|p| p.is_file())
            .unwrap();
        let bin = temp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        for name in ["claude", "codex"] {
            let path = bin.join(name);
            fs::write(&path, format!("#!{}\n{FAKE}", python.display())).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { temp }
    }
    fn root(&self) -> &Path {
        self.temp.path()
    }
    fn invoke(&self, mode: &str, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_aswap"), mode)
            .args(args)
            .output()
            .unwrap()
    }
    fn command(&self, program: impl AsRef<std::ffi::OsStr>, mode: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.root())
            .env("XDG_DATA_HOME", self.root().join("data"))
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env("CLAUDE_CONFIG_DIR", self.root().join("claude"))
            .env("CODEX_HOME", self.root().join("codex"))
            .env("ASWAP_CLAUDE_BIN", self.root().join("bin/claude"))
            .env("ASWAP_CODEX_BIN", self.root().join("bin/codex"))
            .env("FAKE_LOGIN", mode)
            .env("FAKE_LOG", self.root().join("logins.jsonl"));
        command
    }
    fn ok(&self, mode: &str, args: &[&str]) -> Output {
        let out = self.invoke(mode, args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
    fn profile(&self, provider: &str) -> PathBuf {
        self.root()
            .join("data/aswap/profiles")
            .join(provider)
            .join("one")
    }
    fn read(&self, path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }
    /// Claude account `one`, of synthetic account 1, with a usage reading
    /// stuck on a 401.
    fn claude_one(&self) {
        let live = self.root().join("claude");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join(".credentials.json"), br#"{"claudeAiOauth":{"accessToken":"synthetic-old-access","refreshToken":"synthetic-old-refresh"}}"#).unwrap();
        fs::write(live.join(".claude.json"), br#"{"oauthAccount":{"accountUuid":"synthetic-account-1","organizationUuid":"synthetic-org"},"theme":"synthetic-theme"}"#).unwrap();
        self.ok("same", &["add", "claude", "one"]);
        fs::write(
            self.profile("claude").join("usage-cache.json"),
            serde_json::to_vec(&json!({"error":"http-401","http_status":401,"failures":3,
                "next_poll_at":4_000_000_000u64,"fetched_at":1,"last_attempt":1}))
            .unwrap(),
        )
        .unwrap();
    }
}
fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn reauth_saves_the_providers_new_login_to_that_profile_only() {
    let t = Sandbox::new();
    t.claude_one();
    let live_before = fs::read(t.root().join("claude/.credentials.json")).unwrap();
    let out = t.ok("same", &["--json", "reauth", "claude", "one"]);
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["reauthed"]["label"], "one");
    assert_eq!(report["identity"].as_str().unwrap().len(), 8);
    assert!(report["previous_identity"].is_null());
    let auth = t.profile("claude").join(".credentials.json");
    let saved = t.read(&auth);
    assert_eq!(
        saved["claudeAiOauth"]["refreshToken"],
        "synthetic-reauth-refresh"
    );
    assert_eq!(mode(&auth), 0o600);
    // Its settings stay; the usage error and backoff are gone.
    let config = t.read(&t.profile("claude").join(".claude.json"));
    assert_eq!(config["oauthAccount"]["accountUuid"], "synthetic-account-1");
    let cache = t.read(&t.profile("claude").join("usage-cache.json"));
    assert!(
        cache["error"].is_null() && cache["http_status"].is_null(),
        "{cache}"
    );
    assert!(cache["next_poll_at"].as_u64().unwrap() < 4_000_000_000);
    // The replaced login is backed up, and the live login is untouched.
    let backup = PathBuf::from(report["replaced_login_backup"].as_str().unwrap());
    assert_eq!(
        t.read(&backup.join(".credentials.json"))["claudeAiOauth"]["refreshToken"],
        "synthetic-old-refresh"
    );
    assert_eq!(
        fs::read(t.root().join("claude/.credentials.json")).unwrap(),
        live_before
    );
    // The login ran in its own private directory, now gone.
    let reauth = t.root().join("data/aswap/reauth");
    assert_eq!(mode(&reauth), 0o700);
    assert_eq!(fs::read_dir(&reauth).unwrap().count(), 0);
    // No token or account id reached the output.
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !all.contains("synthetic-reauth") && !all.contains("synthetic-account"),
        "{all}"
    );
}

#[test]
fn reauth_refuses_another_account_unless_allowed() {
    let t = Sandbox::new();
    t.claude_one();
    let auth = t.profile("claude").join(".credentials.json");
    let before = fs::read(&auth).unwrap();
    let out = t.invoke("other", &["reauth", "claude", "one"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("different account"), "{stderr}");
    assert!(!stderr.contains("synthetic"), "{stderr}");
    assert_eq!(fs::read(&auth).unwrap(), before);
    let out = t.ok(
        "other",
        &["--json", "reauth", "claude", "one", "--allow-different"],
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(report["identity"], report["previous_identity"]);
    assert_eq!(
        t.read(&auth)["claudeAiOauth"]["refreshToken"],
        "synthetic-reauth-refresh"
    );
    let config = t.read(&t.profile("claude").join(".claude.json"));
    assert_eq!(config["oauthAccount"]["accountUuid"], "synthetic-account-2");
    // Another account's reading isn't this one's.
    assert!(!t.profile("claude").join("usage-cache.json").exists());
}

#[test]
fn a_failed_login_changes_nothing() {
    let t = Sandbox::new();
    t.claude_one();
    let auth = t.profile("claude").join(".credentials.json");
    let before = fs::read(&auth).unwrap();
    let out = t.invoke("fail", &["reauth", "claude", "one"]);
    assert!(!out.status.success());
    assert_eq!(fs::read(&auth).unwrap(), before);
    assert!(t.profile("claude").join("usage-cache.json").exists());
}

#[test]
fn codex_reauth_uses_its_file_store_and_reports_a_keyring_login() {
    let t = Sandbox::new();
    let live = t.root().join("codex");
    fs::create_dir_all(&live).unwrap();
    let claims = json!({"https://api.openai.com/auth":{"chatgpt_account_id":"synthetic-workspace","chatgpt_account_user_id":"synthetic-member-1"}});
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let jwt = format!(
        "synthetic.{}.synthetic",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    );
    fs::write(
        live.join("auth.json"),
        serde_json::to_vec(&json!({"tokens":{"account_id":"synthetic-workspace","access_token":jwt,"refresh_token":"synthetic-old-refresh"}})).unwrap(),
    )
    .unwrap();
    t.ok("same", &["add", "codex", "one"]);
    let out = t.invoke("keyring", &["reauth", "codex", "one"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("keyring"));
    t.ok("same", &["reauth", "codex", "one"]);
    assert_eq!(
        t.read(&t.profile("codex").join("auth.json"))["tokens"]["refresh_token"],
        "synthetic-reauth-refresh"
    );
    // Codex was told to keep its login in its file store.
    let log = fs::read_to_string(t.root().join("logins.jsonl")).unwrap();
    assert!(
        log.lines()
            .all(|l| l == r#"["-c", "cli_auth_credentials_store=\"file\"", "login"]"#),
        "{log}"
    );
}

/// Another account's login never replaces a Codex profile while one of
/// its usage-limit resets is unresolved (pending, or being verified): that
/// reset's reconciliation or verification would read the new account.
/// The same account's login still may.
#[test]
fn another_account_waits_for_a_codex_profiles_unresolved_reset() {
    let t = Sandbox::new();
    let live = t.root().join("codex");
    fs::create_dir_all(&live).unwrap();
    let claims = json!({"https://api.openai.com/auth":{"chatgpt_account_id":"synthetic-workspace","chatgpt_account_user_id":"synthetic-member-1"}});
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let jwt = format!(
        "synthetic.{}.synthetic",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    );
    fs::write(
        live.join("auth.json"),
        serde_json::to_vec(&json!({"tokens":{"account_id":"synthetic-workspace","access_token":jwt,"refresh_token":"synthetic-old-refresh"}})).unwrap(),
    )
    .unwrap();
    t.ok("same", &["add", "codex", "one"]);
    let log = t.root().join("data/aswap/codex-resets.json");
    let auth = t.profile("codex").join("auth.json");
    for unresolved in [
        json!({"pending":{"label":"one","credit_id":"synthetic-credit","idempotency_key":"synthetic-key",
            "weekly_resets_at":4000000000u64,"reason":"synthetic","started_at":1,"attempts":1,"retry_at":1}}),
        json!({"verifying":{"label":"one","key":"synthetic-key","next_at":1,"tries":1,"until":4000000000u64}}),
    ] {
        fs::write(&log, unresolved.to_string()).unwrap();
        let before = fs::read(&auth).unwrap();
        let out = t.invoke("other", &["reauth", "codex", "one", "--allow-different"]);
        assert!(!out.status.success(), "{unresolved}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("reset dismiss"), "{stderr}");
        assert_eq!(fs::read(&auth).unwrap(), before, "{unresolved}");
        t.ok("same", &["reauth", "codex", "one"]);
    }
    // `reset dismiss`, as the refusal says, ends even the verification
    // (with resets off, nothing else would), and the other account may
    // then sign in.
    t.ok("same", &["auto", "codex", "reset", "off"]);
    let out = t.ok("same", &["auto", "codex", "reset", "dismiss"]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("codex:one: dropped the unresolved usage reset"),
        "{said}"
    );
    // Nothing is sent again, so no key is reused: "(same key)" is retry's.
    assert!(!said.contains("same key"), "{said}");
    t.ok("other", &["reauth", "codex", "one", "--allow-different"]);
}

#[test]
fn agy_reauth_is_not_supported() {
    let t = Sandbox::new();
    let out = t.invoke("same", &["reauth", "agy", "one"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("aswap run agy"));
}

#[test]
fn a_running_session_gets_the_new_login() {
    let t = Sandbox::new();
    t.claude_one();
    let out = t
        .command(std::env::current_exe().unwrap(), "same")
        .args(["--exact", "running_child", "--nocapture"])
        .env("ASWAP_REAUTH_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
#[test]
fn running_child() {
    if std::env::var("ASWAP_REAUTH_CHILD").as_deref() != Ok("1") {
        return;
    }
    use aswap::{provider::Provider, shared::View, store::Store};
    let store = Store::from_env().unwrap();
    let state = store.load().unwrap();
    let one = store
        .account(&state, Provider::Claude, Some("one"))
        .unwrap();
    let mut view = View::prepare(&store, &one).unwrap();
    aswap::provider::reauth(&store, Provider::Claude, "one", false).unwrap();
    // The run's next sync (each tick) sees the profile's new login.
    assert!(view.auth_changed(&store, &one));
    view.sync(&store, &one).unwrap();
    let auth: Value =
        serde_json::from_slice(&fs::read(view.path.join(".credentials.json")).unwrap()).unwrap();
    assert_eq!(
        auth["claudeAiOauth"]["accessToken"],
        "synthetic-reauth-access"
    );
    assert_eq!(auth["claudeAiOauth"]["refreshToken"], "aswap-owner-managed");
}

#[test]
fn a_login_without_a_refresh_token_changes_nothing() {
    let t = Sandbox::new();
    t.claude_one();
    let auth = t.profile("claude").join(".credentials.json");
    let before = fs::read(&auth).unwrap();
    let out = t.invoke("norefresh", &["reauth", "claude", "one"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no refresh token"));
    assert_eq!(fs::read(&auth).unwrap(), before);
}

#[test]
fn ctrl_c_during_the_login_leaves_it_to_the_login() {
    let t = Sandbox::new();
    t.claude_one();
    t.ok("sigint", &["reauth", "claude", "one"]);
    assert_eq!(
        t.read(&t.profile("claude").join(".credentials.json"))["claudeAiOauth"]["refreshToken"],
        "synthetic-reauth-refresh"
    );
}

#[test]
fn reauth_keeps_settings_and_retry_after_and_clears_the_refresh_backoff() {
    let t = Sandbox::new();
    t.claude_one();
    let config = t.profile("claude").join(".claude.json");
    let mut value = t.read(&config);
    value["syntheticSetting"] = json!(1);
    value["oauthStale"] = json!("synthetic-stale");
    fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
    let retry = aswap::now() + 3600;
    fs::write(
        t.profile("claude").join("usage-cache.json"),
        serde_json::to_vec(
            // As aswap records a usage 429: Retry-After in seconds, held
            // until usage_retry_until.
            &json!({"error":"http-429","http_status":429,"retry_after":3600,
            "usage_retry_until":retry,"next_poll_at":retry,"fetched_at":1,"last_attempt":1}),
        )
        .unwrap(),
    )
    .unwrap();
    t.ok("same", &["reauth", "claude", "one"]);
    let value = t.read(&config);
    assert_eq!(value["syntheticSetting"], 1, "its other settings stay");
    assert!(
        value.get("oauthStale").is_none(),
        "the old login's account fields go"
    );
    assert_eq!(value["oauthAccount"]["accountUuid"], "synthetic-account-1");
    let cache = t.read(&t.profile("claude").join("usage-cache.json"));
    assert_eq!(
        cache["usage_retry_until"], retry,
        "a provider's Retry-After holds"
    );
    assert!(
        cache["next_poll_at"].as_u64().unwrap() >= retry,
        "no read before the Retry-After ends: {cache}"
    );
    // A token-refresh backoff of the account goes.
    let root = t.root().join("data/aswap");
    let lock = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .find(|n| n.starts_with("claude-") && n.ends_with(".refresh.lock"))
        .expect("the account's refresh lock");
    let backoff = root.join(lock.replace(".refresh.lock", ".refresh-backoff.json"));
    fs::write(&backoff, br#"{"next":4000000000,"failures":3}"#).unwrap();
    t.ok("same", &["reauth", "claude", "one"]);
    assert!(!backoff.exists());
}

#[test]
fn reauth_refuses_while_an_alias_has_a_pending_rotation() {
    let t = Sandbox::new();
    t.claude_one();
    // The same account under a second label, mid-rotation.
    t.ok("same", &["add", "claude", "dup"]);
    let dup = t.root().join("data/aswap/profiles/claude/dup");
    fs::write(dup.join(".credentials.json.pending"), b"{}").unwrap();
    let auth = t.profile("claude").join(".credentials.json");
    let before = fs::read(&auth).unwrap();
    let out = t.invoke("same", &["reauth", "claude", "one"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("an alias has an unresolved pending login"),
        "{stderr}"
    );
    assert_eq!(fs::read(&auth).unwrap(), before);
}

#[test]
fn reauth_removes_login_directories_an_interrupted_one_left() {
    use fs2::FileExt;
    let t = Sandbox::new();
    t.claude_one();
    let parent = t.root().join("data/aswap/reauth");
    fs::create_dir_all(&parent).unwrap();
    let dir = |name: &str, old: bool| {
        let path = parent.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(".credentials.json"), b"{}").unwrap();
        if name != "claude-unlocked" && name != "claude-young" {
            fs::write(path.join(".aswap-reauth.lock"), b"").unwrap();
        }
        if old {
            fs::File::open(&path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(120))
                .unwrap();
        }
        path
    };
    // Left with its lock free, and left before it was locked: both two
    // minutes old. One a running reauth holds, and one just created (it may
    // be a reauth starting) stay.
    let stale = dir("claude-stale", true);
    let unlocked = dir("claude-unlocked", true);
    let running = dir("claude-running", true);
    let held = fs::File::options()
        .write(true)
        .open(running.join(".aswap-reauth.lock"))
        .unwrap();
    held.lock_exclusive().unwrap();
    let young = dir("claude-young", false);
    t.ok("same", &["reauth", "claude", "one"]);
    assert!(!stale.exists() && !unlocked.exists());
    assert!(running.exists() && young.exists());
}

#[test]
fn another_accounts_login_goes_back_out_if_its_account_fields_cant_be_written() {
    let t = Sandbox::new();
    t.claude_one();
    let auth = t.profile("claude").join(".credentials.json");
    let before = t.read(&auth);
    // The profile's config can't be replaced.
    let config = t.profile("claude").join(".claude.json");
    fs::remove_file(&config).unwrap();
    fs::create_dir(&config).unwrap();
    fs::write(config.join("synthetic"), "").unwrap();
    let out = t.invoke("other", &["reauth", "claude", "one", "--allow-different"]);
    assert!(!out.status.success());
    assert_eq!(t.read(&auth)["claudeAiOauth"], before["claudeAiOauth"]);
}

#[test]
fn replaced_logins_are_pruned_to_the_newest_twenty() {
    let t = Sandbox::new();
    t.claude_one();
    let backups = t.root().join("data/aswap/live-backups/claude");
    for n in 0..21 {
        let old = backups.join(format!("before-reauth-old{n:02}"));
        fs::create_dir_all(&old).unwrap();
        fs::File::open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600 - n))
            .unwrap();
    }
    t.ok("same", &["reauth", "claude", "one"]);
    let left: Vec<_> = fs::read_dir(&backups)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with("before-reauth-"))
        .collect();
    assert_eq!(left.len(), 20, "{left:?}");
    assert!(
        !left
            .iter()
            .any(|n| n == "before-reauth-old00" || n == "before-reauth-old01")
    );
}
