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
    let launch = view_auth(&view);
    assert_eq!(
        launch["claudeAiOauth"]["refreshToken"],
        "aswap-owner-managed"
    );
    // `claude auth login` inside the run: the same account, a new login,
    // beside the run's MCP OAuth.
    let mut login = claude_login("new");
    login["mcpOAuth"] = json!({"synthetic|1":{"accessToken":"synthetic-mcp"}});
    store::json_write(&view.path.join(".credentials.json"), &login).unwrap();
    view.sync(&store, &one).unwrap();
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
    store::json_write(&view.path.join(".credentials.json"), &claude_login("other")).unwrap();
    edit(&view.path.join(".claude.json"), |c| {
        c["oauthAccount"] = oauth_account("synthetic-account-2");
    });
    // Reported and kept aside once, however many syncs see it.
    for _ in 0..2 {
        view.sync(&store, &one).unwrap();
        store::json_write(&view.path.join(".credentials.json"), &claude_login("other")).unwrap();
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
    assert!(stderr.contains("until claude:one is free"), "{stderr}");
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
    // A first login creates the account's refresh lock file; a refresh then
    // holds it while a second login lands.
    store::json_write(&view.path.join(".credentials.json"), &claude_login("first")).unwrap();
    view.sync(&store, &one).unwrap();
    let lock = std::fs::read_dir(&store.root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().ends_with(".refresh.lock"))
        .expect("the account's refresh lock");
    let refresh = std::fs::File::open(&lock).unwrap();
    refresh.lock_exclusive().unwrap();
    store::json_write(
        &view.path.join(".credentials.json"),
        &claude_login("second"),
    )
    .unwrap();
    for _ in 0..2 {
        view.sync(&store, &one).unwrap();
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
    view.sync(&store, &one).unwrap();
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
    edit(&view.path.join(".claude.json"), |c| {
        c["oauthAccount"] = oauth_account("synthetic-account-2");
    });
    store::json_write(&view.path.join(".credentials.json"), &claude_login("other")).unwrap();
    for _ in 0..3 {
        view.sync(&store, &one).unwrap();
    }
    assert_eq!(store::json_read::<Value>(&path).unwrap(), before);
    assert_eq!(
        profile_file(&store, ".claude.json")["oauthAccount"]["accountUuid"],
        "synthetic-account-1"
    );
}
