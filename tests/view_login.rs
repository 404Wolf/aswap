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

fn child(name: &str) {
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
