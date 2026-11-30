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
account={'same':'1','other':'2'}.get(mode,'1')
if os.path.basename(sys.argv[0])=='claude':
    assert args==['auth','login'], args
    d=pathlib.Path(os.environ['CLAUDE_CONFIG_DIR'])
    (d/'.credentials.json').write_text(json.dumps({'claudeAiOauth':{
        'accessToken':'synthetic-reauth-access','refreshToken':'synthetic-reauth-refresh',
        'expiresAt':4000000000000}}))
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
