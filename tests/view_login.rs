//! A provider login done inside an `aswap run` (in its private launch view)
//! reaches the profile only when it is the same account, and another
//! account's identity never becomes the profile's. Synthetic logins only.
use aswap::{
    provider::{self, Provider},
    shared::View,
    store::{self, Store},
};
use serde_json::{Value, json};
use std::process::Command;

fn child(name: &str) -> String {
    let t = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", t.path())
        .env("XDG_DATA_HOME", t.path().join("data"))
        .env("CLAUDE_CONFIG_DIR", t.path().join("claude"))
        .env("CODEX_HOME", t.path().join("codex"))
        .env("ASWAP_VIEW_LOGIN_CHILD", name)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}
fn is_child(name: &str) -> bool {
    std::env::var("ASWAP_VIEW_LOGIN_CHILD").as_deref() == Ok(name)
}
fn oauth_account(uuid: &str) -> Value {
    json!({"accountUuid": uuid, "organizationUuid": "synthetic-org"})
}
/// A Claude account `one` whose recorded identity is `synthetic-account-1`.
fn claude_one(store: &Store) -> aswap::store::Account {
    let home = Provider::Claude.current_home().unwrap();
    store::json_write(
        &home.join(".credentials.json"),
        &json!({"claudeAiOauth":{"accessToken":"synthetic-old-access","refreshToken":"synthetic-old-refresh","expiresAt":4_000_000_000_000u64}}),
    )
    .unwrap();
    store::json_write(
        &home.join(".claude.json"),
        &json!({"oauthAccount": oauth_account("synthetic-account-1")}),
    )
    .unwrap();
    provider::add(store, Provider::Claude, "one").unwrap()
}
fn profile_file(store: &Store, name: &str) -> Value {
    store::json_read(&store.profile(Provider::Claude, "one").unwrap().join(name)).unwrap()
}
fn edit(path: &std::path::Path, change: impl FnOnce(&mut Value)) {
    let mut value: Value = store::json_read(path).unwrap_or(json!({}));
    change(&mut value);
    store::json_write(path, &value).unwrap();
}

#[test]
fn another_accounts_identity_in_a_view_never_becomes_the_profiles() {
    child("identity_child");
}
#[test]
fn identity_child() {
    if !is_child("identity_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let mut view = View::prepare(&store, &one).unwrap();
    // A login of another account inside the run records its identity in
    // the view's config.
    edit(&view.path.join(".claude.json"), |c| {
        c["oauthAccount"] = oauth_account("synthetic-account-2");
    });
    view.sync(&store, &one).unwrap();
    assert_eq!(
        profile_file(&store, ".claude.json")["oauthAccount"]["accountUuid"],
        "synthetic-account-1"
    );
    // The same account's own config changes still merge back.
    edit(&view.path.join(".claude.json"), |c| {
        c["oauthAccount"] = oauth_account("synthetic-account-1");
        c["oauthAccount"]["displayName"] = json!("synthetic-name");
    });
    view.sync(&store, &one).unwrap();
    assert_eq!(
        profile_file(&store, ".claude.json")["oauthAccount"]["displayName"],
        "synthetic-name"
    );
}

/// A Claude login as `claude auth login` writes it: the login, then its
/// account in the config.
fn log_in(view: &View, login: &Value, uuid: &str) {
    // After aswap's own last write, by more than the coarse file clock's
    // tick: a login comes seconds after its launch.
    std::thread::sleep(std::time::Duration::from_millis(30));
    store::json_write(&view.path.join(".credentials.json"), login).unwrap();
    edit(&view.path.join(".claude.json"), |c| {
        c["oauthAccount"] = oauth_account(uuid);
    });
}
/// A short settling time, so tests needn't wait the real one.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(200);
/// Two syncs a settling time apart, as a run's ticks are.
fn synced(view: &mut View, store: &Store, account: &aswap::store::Account) {
    view.sync(store, account).unwrap();
    std::thread::sleep(SETTLE + std::time::Duration::from_millis(100));
    view.sync(store, account).unwrap();
}
fn claude_login(value: &str) -> Value {
    json!({"claudeAiOauth":{
        "accessToken": format!("synthetic-{value}-access"),
        "refreshToken": format!("synthetic-{value}-refresh"),
        "expiresAt": 4_000_000_000_000u64,
    }})
}
fn view_auth(view: &View) -> Value {
    store::json_read(&view.path.join(".credentials.json")).unwrap()
}
fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}
fn backups(store: &Store, provider: &str) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(store.root.join("live-backups").join(provider))
        .map(|d| d.map(|e| e.unwrap().path()).collect())
        .unwrap_or_default()
}

#[test]
fn a_claude_login_inside_a_run_is_saved_to_its_profile() {
    child("claude_login_child");
}
#[test]
fn claude_login_child() {
    if !is_child("claude_login_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    let launch = view_auth(&view);
    assert_eq!(
        launch["claudeAiOauth"]["refreshToken"],
        "aswap-owner-managed"
    );
    // `claude auth login` inside the run: the same account, a new login,
    // beside the run's MCP OAuth.
    let mut login = claude_login("new");
    login["mcpOAuth"] = json!({"synthetic|1":{"accessToken":"synthetic-mcp"}});
    log_in(&view, &login, "synthetic-account-1");
    synced(&mut view, &store, &one);
    let path = store
        .profile(Provider::Claude, "one")
        .unwrap()
        .join(".credentials.json");
    let saved: Value = store::json_read(&path).unwrap();
    assert_eq!(saved["claudeAiOauth"], login["claudeAiOauth"]);
    assert!(
        saved.get("mcpOAuth").is_none(),
        "MCP OAuth stays the store's"
    );
    assert_eq!(mode(&path), 0o600);
    // The view is back to a launch copy, of the new login.
    let after = view_auth(&view);
    assert_eq!(
        after["claudeAiOauth"]["accessToken"],
        "synthetic-new-access"
    );
    assert_eq!(
        after["claudeAiOauth"]["refreshToken"],
        "aswap-owner-managed"
    );
    assert!(backups(&store, "claude").is_empty());
}

#[test]
fn a_launch_copy_is_never_saved_as_a_login() {
    child("launch_copy_child");
}
#[test]
fn launch_copy_child() {
    if !is_child("launch_copy_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let path = store
        .profile(Provider::Claude, "one")
        .unwrap()
        .join(".credentials.json");
    let before: Value = store::json_read(&path).unwrap();
    let mut view = View::prepare(&store, &one).unwrap();
    // A changed access token with the placeholder refresh token, and one
    // with no refresh token at all (an access-only copy): neither is a login.
    for refresh in [Some("aswap-owner-managed"), None] {
        let mut copy = view_auth(&view);
        copy["claudeAiOauth"]["accessToken"] = json!("synthetic-other-access");
        match refresh {
            Some(r) => copy["claudeAiOauth"]["refreshToken"] = json!(r),
            None => {
                copy["claudeAiOauth"]
                    .as_object_mut()
                    .unwrap()
                    .remove("refreshToken");
            }
        }
        store::json_write(&view.path.join(".credentials.json"), &copy).unwrap();
        view.sync(&store, &one).unwrap();
        assert_eq!(
            store::json_read::<Value>(&path).unwrap(),
            before,
            "{refresh:?}"
        );
        assert_eq!(
            view_auth(&view)["claudeAiOauth"]["accessToken"],
            "synthetic-old-access"
        );
    }
    assert!(backups(&store, "claude").is_empty());
}

#[test]
fn another_accounts_login_inside_a_run_is_kept_aside_not_saved() {
    let stderr = child("other_login_child");
    assert!(stderr.contains("it is a different account"), "{stderr}");
    assert_eq!(stderr.matches("was not saved").count(), 1, "{stderr}");
}
#[test]
fn other_login_child() {
    if !is_child("other_login_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let path = store
        .profile(Provider::Claude, "one")
        .unwrap()
        .join(".credentials.json");
    let before: Value = store::json_read(&path).unwrap();
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    std::thread::sleep(std::time::Duration::from_millis(30));
    store::json_write(&view.path.join(".credentials.json"), &claude_login("other")).unwrap();
    edit(&view.path.join(".claude.json"), |c| {
        c["oauthAccount"] = oauth_account("synthetic-account-2");
    });
    // Reported and kept aside once, however many syncs see it.
    for _ in 0..2 {
        synced(&mut view, &store, &one);
        log_in(&view, &claude_login("other"), "synthetic-account-2");
    }
    assert_eq!(store::json_read::<Value>(&path).unwrap(), before);
    assert_eq!(
        profile_file(&store, ".claude.json")["oauthAccount"]["accountUuid"],
        "synthetic-account-1"
    );
    let kept = backups(&store, "claude");
    assert_eq!(kept.len(), 1, "{kept:?}");
    let backup: Value = store::json_read(&kept[0].join(".credentials.json")).unwrap();
    assert_eq!(
        backup["claudeAiOauth"],
        claude_login("other")["claudeAiOauth"]
    );
    assert_eq!(mode(&kept[0].join(".credentials.json")), 0o600);
}

#[test]
fn a_login_held_by_a_busy_account_is_kept_until_it_is_saved() {
    let stderr = child("busy_login_child");
    assert!(
        stderr.contains("isn't saved to claude:one yet (a token refresh"),
        "{stderr}"
    );
}
#[test]
fn busy_login_child() {
    if !is_child("busy_login_child") {
        return;
    }
    use fs2::FileExt;
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let path = store
        .profile(Provider::Claude, "one")
        .unwrap()
        .join(".credentials.json");
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    // A first login creates the account's refresh lock file; a refresh then
    // holds it while a second login lands.
    log_in(&view, &claude_login("first"), "synthetic-account-1");
    synced(&mut view, &store, &one);
    let lock = std::fs::read_dir(&store.root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().ends_with(".refresh.lock"))
        .expect("the account's refresh lock");
    let refresh = std::fs::File::open(&lock).unwrap();
    refresh.lock_exclusive().unwrap();
    log_in(&view, &claude_login("second"), "synthetic-account-1");
    for _ in 0..2 {
        synced(&mut view, &store, &one);
        // Held: the view keeps the login, the profile still has the first.
        assert_eq!(
            view_auth(&view)["claudeAiOauth"],
            claude_login("second")["claudeAiOauth"]
        );
        let saved: Value = store::json_read(&path).unwrap();
        assert_eq!(
            saved["claudeAiOauth"],
            claude_login("first")["claudeAiOauth"]
        );
    }
    // Kept aside once, so the run's exit can't lose it.
    let kept = backups(&store, "claude");
    assert_eq!(kept.len(), 1, "{kept:?}");
    FileExt::unlock(&refresh).unwrap();
    synced(&mut view, &store, &one);
    let saved: Value = store::json_read(&path).unwrap();
    assert_eq!(
        saved["claudeAiOauth"],
        claude_login("second")["claudeAiOauth"]
    );
    assert_eq!(
        view_auth(&view)["claudeAiOauth"]["refreshToken"],
        "aswap-owner-managed"
    );
}

/// A Codex login naming its workspace membership.
fn codex_login(member: &str, value: &str) -> Value {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let claims = json!({"https://api.openai.com/auth": {
        "chatgpt_account_id": "synthetic-workspace",
        "chatgpt_account_user_id": member,
    }, "synthetic": value});
    let access = format!(
        "synthetic.{}.synthetic",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    );
    json!({"tokens":{"account_id":"synthetic-workspace","access_token":access,
        "refresh_token":format!("synthetic-{value}-refresh")}})
}

#[test]
fn a_codex_login_inside_a_run_is_saved_and_a_lost_one_is_reported() {
    let stderr = child("codex_login_child");
    assert!(stderr.contains("keyring"), "{stderr}");
    assert!(stderr.contains("aswap reauth codex one"), "{stderr}");
}
#[test]
fn codex_login_child() {
    if !is_child("codex_login_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let home = Provider::Codex.current_home().unwrap();
    store::json_write(
        &home.join("auth.json"),
        &codex_login("synthetic-member-1", "old"),
    )
    .unwrap();
    let one = provider::add(&store, Provider::Codex, "one").unwrap();
    let path = store
        .profile(Provider::Codex, "one")
        .unwrap()
        .join("auth.json");
    let mut view = View::prepare(&store, &one).unwrap();
    let auth = view.path.join("auth.json");
    // The launch copy has an empty refresh token: never a login.
    let copy: Value = store::json_read(&auth).unwrap();
    assert_eq!(copy.pointer("/tokens/refresh_token"), Some(&json!("")));
    view.sync(&store, &one).unwrap();
    assert_eq!(
        store::json_read::<Value>(&path).unwrap(),
        codex_login("synthetic-member-1", "old")
    );
    // `codex login` in the run: saved.
    store::json_write(&auth, &codex_login("synthetic-member-1", "new")).unwrap();
    view.sync(&store, &one).unwrap();
    assert_eq!(
        store::json_read::<Value>(&path).unwrap(),
        codex_login("synthetic-member-1", "new")
    );
    assert_eq!(
        store::json_read::<Value>(&auth)
            .unwrap()
            .pointer("/tokens/refresh_token"),
        Some(&json!(""))
    );
    // Another member's login is not.
    store::json_write(&auth, &codex_login("synthetic-member-2", "other")).unwrap();
    view.sync(&store, &one).unwrap();
    assert_eq!(
        store::json_read::<Value>(&path).unwrap(),
        codex_login("synthetic-member-1", "new")
    );
    // A login Codex kept outside its file store leaves no login file: reported.
    std::fs::remove_file(&auth).unwrap();
    view.sync(&store, &one).unwrap();
    assert!(auth.exists(), "the run gets its launch copy back");
}

#[test]
fn a_logout_then_another_accounts_login_in_a_run_changes_nothing() {
    let stderr = child("logout_child");
    assert!(stderr.contains("different account"), "{stderr}");
}
#[test]
fn logout_child() {
    if !is_child("logout_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let path = store
        .profile(Provider::Claude, "one")
        .unwrap()
        .join(".credentials.json");
    let before: Value = store::json_read(&path).unwrap();
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    // `/logout` drops the view's account fields...
    edit(&view.path.join(".claude.json"), |c| {
        c.as_object_mut().unwrap().remove("oauthAccount");
    });
    view.sync(&store, &one).unwrap();
    assert_eq!(
        profile_file(&store, ".claude.json")["oauthAccount"]["accountUuid"],
        "synthetic-account-1",
        "a logout never removes the profile's account"
    );
    // ...and `/login` as another account writes its own.
    log_in(&view, &claude_login("other"), "synthetic-account-2");
    for _ in 0..2 {
        synced(&mut view, &store, &one);
    }
    assert_eq!(store::json_read::<Value>(&path).unwrap(), before);
    assert_eq!(
        profile_file(&store, ".claude.json")["oauthAccount"]["accountUuid"],
        "synthetic-account-1"
    );
}

fn claude_auth(store: &Store, label: &str) -> Value {
    store::json_read(
        &store
            .profile(Provider::Claude, label)
            .unwrap()
            .join(".credentials.json"),
    )
    .unwrap()
}
/// Makes the config older than the login: as when `claude auth login` has
/// written its login and not yet its account.
fn config_older(view: &View) {
    let config = std::fs::File::options()
        .write(true)
        .open(view.path.join(".claude.json"))
        .unwrap();
    config
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(5))
        .unwrap();
}

#[test]
fn a_login_whose_account_isnt_written_yet_waits_for_it() {
    child("unsettled_child");
}
#[test]
fn unsettled_child() {
    if !is_child("unsettled_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let before = claude_auth(&store, "one");
    let mut view = View::prepare(&store, &one).unwrap();
    // Another account's login lands while the config still names the
    // profile's account: (a) syncs back to back see the same pair again
    // and again, (b) a config rewrite keeping that account makes the
    // config newer than the login.
    store::json_write(&view.path.join(".credentials.json"), &claude_login("other")).unwrap();
    for _ in 0..3 {
        view.sync(&store, &one).unwrap();
    }
    view.sync_last(&store, &one).unwrap();
    assert_eq!(claude_auth(&store, "one"), before, "back-to-back syncs");
    edit(&view.path.join(".claude.json"), |c| {
        c["syntheticRewrite"] = json!(1);
    });
    view.sync(&store, &one).unwrap();
    assert_eq!(claude_auth(&store, "one"), before, "a newer config");
    assert_eq!(
        view_auth(&view)["claudeAiOauth"],
        claude_login("other")["claudeAiOauth"]
    );
    // Its account lands: refused, never saved.
    edit(&view.path.join(".claude.json"), |c| {
        c["oauthAccount"] = oauth_account("synthetic-account-2");
    });
    view.set_login_settle(SETTLE);
    synced(&mut view, &store, &one);
    assert_eq!(claude_auth(&store, "one"), before);
    // The same account's login is saved once it held still long enough,
    // and only with its account file no older than the login.
    store::json_write(&view.path.join(".credentials.json"), &claude_login("new")).unwrap();
    edit(&view.path.join(".claude.json"), |c| {
        c["oauthAccount"] = oauth_account("synthetic-account-1");
    });
    config_older(&view);
    synced(&mut view, &store, &one);
    assert_eq!(claude_auth(&store, "one"), before, "an older account file");
    edit(&view.path.join(".claude.json"), |c| {
        c["syntheticRewrite"] = json!(2);
    });
    view.sync(&store, &one).unwrap();
    assert_eq!(
        claude_auth(&store, "one")["claudeAiOauth"],
        claude_login("new")["claudeAiOauth"]
    );
}

#[test]
fn a_login_not_settled_when_the_run_ends_is_backed_up() {
    let stderr = child("unsettled_last_child");
    assert!(
        stderr.contains("Save it with: aswap restore claude one"),
        "{stderr}"
    );
}
#[test]
fn unsettled_last_child() {
    if !is_child("unsettled_last_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let mut view = View::prepare(&store, &one).unwrap();
    store::json_write(&view.path.join(".credentials.json"), &claude_login("new")).unwrap();
    config_older(&view);
    view.sync_last(&store, &one).unwrap();
    let kept = backups(&store, "claude");
    assert_eq!(kept.len(), 1, "{kept:?}");
    let backup: Value = store::json_read(&kept[0].join(".credentials.json")).unwrap();
    assert_eq!(
        backup["claudeAiOauth"],
        claude_login("new")["claudeAiOauth"]
    );
}

#[test]
fn a_login_that_fails_to_save_is_kept_and_saved_later() {
    child("install_fails_child");
}
#[test]
fn install_fails_child() {
    if !is_child("install_fails_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let before = claude_auth(&store, "one");
    let auth = store
        .profile(Provider::Claude, "one")
        .unwrap()
        .join(".credentials.json");
    let aside = auth.with_extension("aside");
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    log_in(&view, &claude_login("new"), "synthetic-account-1");
    // The profile's login can't be read or written: the sync fails further
    // on, but the login stays in the view and is backed up.
    std::fs::rename(&auth, &aside).unwrap();
    std::fs::create_dir(&auth).unwrap();
    std::fs::write(auth.join("synthetic"), "").unwrap();
    assert!(view.sync(&store, &one).is_err());
    std::thread::sleep(SETTLE * 2);
    assert!(view.sync(&store, &one).is_err());
    std::fs::remove_dir_all(&auth).unwrap();
    std::fs::rename(&aside, &auth).unwrap();
    assert_eq!(claude_auth(&store, "one"), before);
    assert_eq!(
        view_auth(&view)["claudeAiOauth"],
        claude_login("new")["claudeAiOauth"]
    );
    assert_eq!(backups(&store, "claude").len(), 1);
    synced(&mut view, &store, &one);
    assert_eq!(
        claude_auth(&store, "one")["claudeAiOauth"],
        claude_login("new")["claudeAiOauth"]
    );
}

/// A second Claude account `two`, of synthetic account 2.
fn claude_two(store: &Store) -> aswap::store::Account {
    let home = Provider::Claude.current_home().unwrap();
    store::json_write(&home.join(".credentials.json"), &claude_login("two")).unwrap();
    store::json_write(
        &home.join(".claude.json"),
        &json!({"oauthAccount": oauth_account("synthetic-account-2")}),
    )
    .unwrap();
    provider::add(store, Provider::Claude, "two").unwrap()
}

#[test]
fn a_switch_saves_or_keeps_the_runs_login_first() {
    child("switch_child");
}
#[test]
fn switch_child() {
    if !is_child("switch_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let two = claude_two(&store);
    let mut view = View::prepare(&store, &one).unwrap();
    store::json_write(&view.path.join(".credentials.json"), &claude_login("new")).unwrap();
    config_older(&view);
    view.select(&store, &two).unwrap();
    assert_eq!(
        view_auth(&view)["claudeAiOauth"]["accessToken"],
        "synthetic-two-access"
    );
    let kept = backups(&store, "claude");
    assert_eq!(kept.len(), 1, "{kept:?}");
    let backup: Value = store::json_read(&kept[0].join(".credentials.json")).unwrap();
    assert_eq!(
        backup["claudeAiOauth"],
        claude_login("new")["claudeAiOauth"]
    );
}

#[test]
fn another_runs_new_login_never_replaces_a_login_not_yet_saved() {
    child("hand_out_child");
}
#[test]
fn hand_out_child() {
    if !is_child("hand_out_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let a = View::prepare(&store, &one).unwrap();
    // Run a is live: a new login of its account is handed to it at once.
    let lease = store.lease(&one).unwrap();
    lease.view(&a.path).unwrap();
    let mut b = View::prepare(&store, &one).unwrap();
    b.set_login_settle(SETTLE);
    store::json_write(&a.path.join(".credentials.json"), &claude_login("first")).unwrap();
    log_in(&b, &claude_login("second"), "synthetic-account-1");
    synced(&mut b, &store, &one);
    assert_eq!(
        claude_auth(&store, "one")["claudeAiOauth"],
        claude_login("second")["claudeAiOauth"]
    );
    assert_eq!(
        view_auth(&a)["claudeAiOauth"],
        claude_login("first")["claudeAiOauth"]
    );
}

#[test]
fn a_login_after_a_logout_with_no_account_is_not_saved() {
    let stderr = child("no_account_child");
    assert!(stderr.contains("can't tell which account"), "{stderr}");
}
#[test]
fn no_account_child() {
    if !is_child("no_account_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let before = claude_auth(&store, "one");
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    std::thread::sleep(std::time::Duration::from_millis(30));
    store::json_write(&view.path.join(".credentials.json"), &claude_login("new")).unwrap();
    edit(&view.path.join(".claude.json"), |c| {
        c.as_object_mut().unwrap().remove("oauthAccount");
    });
    synced(&mut view, &store, &one);
    assert_eq!(claude_auth(&store, "one"), before);
}

#[test]
fn a_follower_never_saves_a_runs_login() {
    let stderr = child("follower_child");
    assert!(stderr.contains("takes its logins from another"), "{stderr}");
}
#[test]
fn follower_child() {
    if !is_child("follower_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let before = claude_auth(&store, "one");
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    store::json_write(
        &store.root.join("coordination.json"),
        &json!({"host": "synthetic-owner"}),
    )
    .unwrap();
    log_in(&view, &claude_login("new"), "synthetic-account-1");
    synced(&mut view, &store, &one);
    assert_eq!(claude_auth(&store, "one"), before);
}

#[test]
fn a_login_is_held_while_a_rotation_is_pending() {
    let stderr = child("pending_child");
    assert!(stderr.contains("rotation pending"), "{stderr}");
}
#[test]
fn pending_child() {
    if !is_child("pending_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let before = claude_auth(&store, "one");
    let profile = store.profile(Provider::Claude, "one").unwrap();
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    store::json_write(&profile.join(".credentials.json.pending"), &json!({})).unwrap();
    log_in(&view, &claude_login("new"), "synthetic-account-1");
    synced(&mut view, &store, &one);
    assert_eq!(claude_auth(&store, "one"), before);
    assert_eq!(
        view_auth(&view)["claudeAiOauth"],
        claude_login("new")["claudeAiOauth"]
    );
}

#[test]
fn refused_logins_never_prune_a_held_one() {
    child("budget_child");
}
#[test]
fn budget_child() {
    if !is_child("budget_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let backups = store.root.join("live-backups/claude");
    let aged = |name: String, secs: u64| {
        let path = backups.join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))
            .unwrap();
        path
    };
    // The oldest backup is a held login; twenty never-saved ones follow.
    let held = aged("view-login-held-synthetic".into(), 7200);
    for n in 0..20 {
        aged(format!("view-login-kept-synthetic{n:02}"), 3600 - n);
    }
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    log_in(&view, &claude_login("other"), "synthetic-account-2");
    synced(&mut view, &store, &one);
    let kept = std::fs::read_dir(&backups)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("view-login-kept-")
        })
        .count();
    assert_eq!(kept, 20);
    assert!(held.exists(), "a held login has its own budget");
}

#[test]
fn a_login_held_when_the_run_ends_says_how_to_save_it() {
    let stderr = child("held_last_child");
    assert!(stderr.contains("The next sync tries again"), "{stderr}");
    assert!(
        stderr.contains("Save it with: aswap restore claude one --from"),
        "{stderr}"
    );
}
#[test]
fn held_last_child() {
    if !is_child("held_last_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let before = claude_auth(&store, "one");
    let profile = store.profile(Provider::Claude, "one").unwrap();
    store::json_write(&profile.join(".credentials.json.pending"), &json!({})).unwrap();
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    log_in(&view, &claude_login("new"), "synthetic-account-1");
    synced(&mut view, &store, &one);
    view.sync_last(&store, &one).unwrap();
    assert_eq!(claude_auth(&store, "one"), before);
    assert_eq!(backups(&store, "claude").len(), 1);
}

#[test]
fn a_login_whose_account_lands_first_is_saved() {
    child("config_first_child");
}
#[test]
fn config_first_child() {
    if !is_child("config_first_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    // Claude writes the account, then the login, at a sign-in and at its
    // own refreshes.
    std::thread::sleep(std::time::Duration::from_millis(30));
    edit(&view.path.join(".claude.json"), |c| {
        c["oauthAccount"] = oauth_account("synthetic-account-1");
    });
    std::thread::sleep(std::time::Duration::from_millis(30));
    store::json_write(&view.path.join(".credentials.json"), &claude_login("new")).unwrap();
    synced(&mut view, &store, &one);
    assert_eq!(
        claude_auth(&store, "one")["claudeAiOauth"],
        claude_login("new")["claudeAiOauth"]
    );
}

#[test]
fn a_config_untouched_since_the_launch_never_vouches_for_a_login() {
    child("stale_config_child");
}
#[test]
fn stale_config_child() {
    if !is_child("stale_config_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let before = claude_auth(&store, "one");
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    // Another account's login lands; the config still holds what it held
    // before aswap wrote this view's login.
    std::thread::sleep(std::time::Duration::from_millis(30));
    store::json_write(&view.path.join(".credentials.json"), &claude_login("other")).unwrap();
    synced(&mut view, &store, &one);
    synced(&mut view, &store, &one);
    assert_eq!(claude_auth(&store, "one"), before);
    assert_eq!(
        view_auth(&view)["claudeAiOauth"],
        claude_login("other")["claudeAiOauth"]
    );
}

#[test]
fn a_login_whose_backup_fails_stays_in_the_run() {
    let stderr = child("backup_fails_child");
    assert!(stderr.contains("or backed up"), "{stderr}");
}
#[test]
fn backup_fails_child() {
    if !is_child("backup_fails_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let two = claude_two(&store);
    let before = claude_auth(&store, "one");
    // Backups can't be written.
    std::fs::create_dir_all(store.root.join("live-backups")).unwrap();
    std::fs::write(store.root.join("live-backups/claude"), "").unwrap();
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    log_in(&view, &claude_login("other"), "synthetic-account-3");
    synced(&mut view, &store, &one);
    assert_eq!(claude_auth(&store, "one"), before);
    // Refused and not backed up: the view keeps it, and a switch that
    // would replace it is refused.
    assert_eq!(
        view_auth(&view)["claudeAiOauth"],
        claude_login("other")["claudeAiOauth"]
    );
    assert!(view.select(&store, &two).is_err());
    assert_eq!(
        view_auth(&view)["claudeAiOauth"],
        claude_login("other")["claudeAiOauth"]
    );
}

#[test]
fn a_changed_account_starts_the_wait_again() {
    child("identity_restart_child");
}
#[test]
fn identity_restart_child() {
    if !is_child("identity_restart_child") {
        return;
    }
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(std::time::Duration::from_millis(400));
    log_in(&view, &claude_login("other"), "synthetic-account-1");
    view.sync(&store, &one).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(250));
    // Same login, another account now: the wait starts again.
    edit(&view.path.join(".claude.json"), |c| {
        c["oauthAccount"] = oauth_account("synthetic-account-2");
    });
    view.sync(&store, &one).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(250));
    view.sync(&store, &one).unwrap();
    assert!(backups(&store, "claude").is_empty(), "not settled yet");
    std::thread::sleep(std::time::Duration::from_millis(250));
    view.sync(&store, &one).unwrap();
    assert_eq!(backups(&store, "claude").len(), 1, "settled, and refused");
}

/// Another account's login lands after aswap rewrote the view, with the
/// config from before that rewrite: it must never be vouched for.
fn never_vouched_after_a_rewrite(rewrite: impl FnOnce(&Store, &aswap::store::Account, &mut View)) {
    let store = Store::from_env().unwrap();
    let one = claude_one(&store);
    let mut view = View::prepare(&store, &one).unwrap();
    view.set_login_settle(SETTLE);
    std::thread::sleep(std::time::Duration::from_millis(30));
    edit(&view.path.join(".claude.json"), |c| {
        c["syntheticRewrite"] = json!(1);
    });
    std::thread::sleep(std::time::Duration::from_millis(30));
    rewrite(&store, &one, &mut view);
    let before = claude_auth(&store, "one");
    std::thread::sleep(std::time::Duration::from_millis(30));
    store::json_write(&view.path.join(".credentials.json"), &claude_login("other")).unwrap();
    synced(&mut view, &store, &one);
    synced(&mut view, &store, &one);
    assert_eq!(claude_auth(&store, "one"), before);
}

#[test]
fn a_config_older_than_a_hand_out_never_vouches() {
    child("hand_out_mark_child");
}
#[test]
fn hand_out_mark_child() {
    if !is_child("hand_out_mark_child") {
        return;
    }
    never_vouched_after_a_rewrite(|store, one, view| {
        // Another run of the account saves a login: this run gets it.
        let lease = store.lease(one).unwrap();
        lease.view(&view.path).unwrap();
        std::mem::forget(lease);
        let mut other = View::prepare(store, one).unwrap();
        other.set_login_settle(SETTLE);
        log_in(&other, &claude_login("second"), "synthetic-account-1");
        synced(&mut other, store, one);
        assert_eq!(
            view_auth(view)["claudeAiOauth"]["accessToken"],
            "synthetic-second-access"
        );
    });
}

#[test]
fn a_config_older_than_a_syncs_rewrite_never_vouches() {
    child("sync_mark_child");
}
#[test]
fn sync_mark_child() {
    if !is_child("sync_mark_child") {
        return;
    }
    never_vouched_after_a_rewrite(|store, one, view| {
        // A changed launch copy in the view: the sync rewrites it.
        let mut copy = view_auth(view);
        copy["claudeAiOauth"]["accessToken"] = json!("synthetic-stray-access");
        store::json_write(&view.path.join(".credentials.json"), &copy).unwrap();
        view.sync(store, one).unwrap();
        assert_eq!(
            view_auth(view)["claudeAiOauth"]["accessToken"],
            "synthetic-old-access"
        );
    });
}
