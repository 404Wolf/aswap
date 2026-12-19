//! Stored logins: their expiry, the access-only copies handed to runs, and
//! installing a login into a profile and its aliases. aswap never refreshes
//! a login itself: the provider CLIs refresh their own (docs/ASWAPD-DESIGN.md
//! rule 1). Secrets never implement Debug or logging.
use crate::{
    provider::Provider,
    store::{self, Account, Store},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};

/// When a stored login's access token expires (Unix seconds), if it says.
pub fn expires_at(provider: Provider, auth: &Value) -> Option<u64> {
    match provider {
        Provider::Agy => crate::agy::expires_at(auth),
        Provider::Claude => auth
            .pointer("/claudeAiOauth/expiresAt")?
            .as_u64()
            .map(|t| t / 1000),
        Provider::Codex => {
            let token = auth.pointer("/tokens/access_token")?.as_str()?;
            let bytes = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
            serde_json::from_slice::<Value>(&bytes)
                .ok()?
                .get("exp")?
                .as_u64()
        }
    }
}

/// Lowercase hex SHA-256 of `bytes`.
pub(crate) fn bytes_hash(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The login without any refresh-capable field: what an isolated helper or
/// a follower may hold.
pub fn access_only(provider: Provider, auth: &Value) -> Value {
    let mut auth = auth.clone();
    fn strip(value: &mut Value) {
        match value {
            Value::Object(map) => {
                map.retain(|k, _| {
                    !matches!(
                        k.to_ascii_lowercase().as_str(),
                        "refreshtoken" | "refresh_token"
                    )
                });
                for v in map.values_mut() {
                    strip(v);
                }
            }
            Value::Array(values) => {
                for v in values {
                    strip(v);
                }
            }
            _ => {}
        }
    }
    strip(&mut auth);
    if provider == Provider::Claude {
        if let Some(o) = auth.get_mut("claudeAiOauth").and_then(Value::as_object_mut) {
            o.remove("refreshToken");
        }
    } else if let Some(o) = auth.get_mut("tokens").and_then(Value::as_object_mut) {
        o.insert("refresh_token".into(), json!(""));
    }
    auth
}

/// The refresh token a Claude launch copy carries in place of the real one.
pub const OWNER_MANAGED: &str = "aswap-owner-managed";

/// The login a run's view gets. Native Claude's 401 recovery first requires
/// a nonempty refresh field, then reloads a changed access token from disk:
/// a public non-credential sentinel enables that reload path without
/// handing out a refresh-capable token, and a later expiry keeps Claude
/// from trying to refresh with the sentinel.
pub fn launch_auth(provider: Provider, auth: &Value) -> Value {
    // agy keeps its own login fresh in the view, so it gets the whole login;
    // a newer one is written back to the profile (View::sync).
    if provider == Provider::Agy {
        return auth.clone();
    }
    let mut auth = access_only(provider, auth);
    if provider == Provider::Claude {
        if let Some(o) = auth.get_mut("claudeAiOauth").and_then(Value::as_object_mut) {
            o.insert("refreshToken".into(), json!(OWNER_MANAGED));
            if let Some(expiry) = o.get("expiresAt").and_then(Value::as_u64) {
                o.insert("expiresAt".into(), json!(expiry.saturating_add(86400000)));
            }
        }
    } else if auth
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .is_some_and(|token| !token.is_empty())
        && !auth
            .get("OPENAI_API_KEY")
            .and_then(Value::as_str)
            .is_some_and(|key| !key.is_empty())
    {
        auth["auth_mode"] = json!("chatgptAuthTokens");
    }
    auth
}

/// What a store-lock holder gets when an account's refresh lock is taken
/// (a credential write is running): drop the store lock and try again.
pub const BUSY: &str = "a credential write is in progress; retry";

/// Every other label holding the same login (by identity fingerprint): an
/// install rewrites them all.
pub(crate) fn aliases(store: &Store, account: &Account) -> crate::Result<Vec<Account>> {
    Ok(
        crate::identity::duplicates(store, account, &store.load()?.accounts)
            .into_iter()
            .map(|label| Account {
                provider: account.provider,
                label,
            })
            .collect(),
    )
}

fn login_path(store: &Store, account: &Account) -> crate::Result<std::path::PathBuf> {
    Ok(store
        .profile(account.provider, &account.label)?
        .join(account.provider.auth_file()))
}

/// Make `auth` the profile's login, hand it to every running view of the
/// account and copy it to its `aliases`. Caller holds the store lock.
pub(crate) fn install_login(
    store: &Store,
    account: &Account,
    aliases: &[Account],
    auth: &Value,
) -> crate::Result<()> {
    store::json_write(&login_path(store, account)?, auth)?;
    // The old access token may already be revoked. Update running views now.
    crate::shared::hand_out(store, account, auth);
    propagate(store, aliases, auth)?;
    crate::usage::credentials_changed(store, account)
}

/// Keep duplicate labels on the same login while preserving unrelated
/// per-profile credential extensions. Caller holds the store lock.
fn propagate(store: &Store, aliases: &[Account], auth: &Value) -> crate::Result<()> {
    for other in aliases {
        let path = login_path(store, other)?;
        let mut saved: Value = store::json_read(&path)?;
        let field = if other.provider == Provider::Claude {
            "claudeAiOauth"
        } else {
            "tokens"
        };
        if let Some(value) = auth.get(field) {
            saved[field] = value.clone();
        }
        if other.provider == Provider::Codex
            && let Some(value) = auth.get("last_refresh")
        {
            saved["last_refresh"] = value.clone();
        }
        store::json_write(&path, &saved)?;
        crate::shared::hand_out(store, other, &saved);
        crate::usage::credentials_changed(store, other)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_copies_never_carry_a_refresh_token() {
        let claude = json!({"claudeAiOauth":{"accessToken":"synthetic-access",
            "refreshToken":"synthetic-refresh","expiresAt":1000u64}});
        let launched = launch_auth(Provider::Claude, &claude);
        assert_eq!(launched["claudeAiOauth"]["refreshToken"], OWNER_MANAGED);
        assert_eq!(launched["claudeAiOauth"]["expiresAt"], 86401000u64);
        assert!(
            access_only(Provider::Claude, &claude)["claudeAiOauth"]
                .get("refreshToken")
                .is_none()
        );
        let access = format!("synthetic.{}.synthetic", URL_SAFE_NO_PAD.encode(b"{}"));
        let codex = json!({"tokens":{"access_token":access,
            "refresh_token":"synthetic-refresh","nested":[{"refreshToken":"x"}]}});
        let launched = launch_auth(Provider::Codex, &codex);
        assert_eq!(launched["tokens"]["refresh_token"], "");
        assert!(
            launched["tokens"]["nested"][0]
                .get("refreshToken")
                .is_none()
        );
        assert_eq!(launched["auth_mode"], "chatgptAuthTokens");
        let api = json!({"OPENAI_API_KEY":"synthetic-key"});
        assert_eq!(launch_auth(Provider::Codex, &api), api);
    }

    #[test]
    fn expiry_reads_each_providers_own_field() {
        let claude = json!({"claudeAiOauth":{"expiresAt":1234000u64}});
        assert_eq!(expires_at(Provider::Claude, &claude), Some(1234));
        let claims = URL_SAFE_NO_PAD.encode(br#"{"exp":1234}"#);
        let codex = json!({"tokens":{"access_token":format!("synthetic.{claims}.synthetic")}});
        assert_eq!(expires_at(Provider::Codex, &codex), Some(1234));
        assert_eq!(expires_at(Provider::Codex, &json!({})), None);
    }
}
