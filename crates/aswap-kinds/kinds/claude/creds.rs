//! `claude-sentinel`: the access-only form of a login (ported from the
//! legacy `creds.rs`, `launch_auth`).
//!
//! Every refresh-capable field is removed. The CLI's 401 recovery first
//! requires a nonempty refresh field, then reloads a changed access token
//! from disk: a public, non-credential sentinel in `refreshToken` enables
//! that reload without handing out a refresh token, and an expiry a day
//! later keeps the CLI from trying to refresh with the sentinel (the hub
//! delivers each new access token before the old one expires).
use aswap_core::KindError;
use serde_json::{Value, json};

/// The id the manifest's `credentials.access_only` names.
pub(super) const ID: &str = "claude-sentinel";

/// The refresh field's value in an access-only login: public, not a
/// credential.
pub const OWNER_MANAGED: &str = "aswap-owner-managed";

/// How much later the access-only login says it expires.
const EXPIRY_PUSH_MS: u64 = 86_400_000;

const OAUTH: &str = "claudeAiOauth";

/// Removes every field whose name mentions a refresh, at any depth.
fn strip(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|key, _| !key.to_ascii_lowercase().contains("refresh"));
            map.values_mut().for_each(strip);
        }
        Value::Array(items) => items.iter_mut().for_each(strip),
        _ => {}
    }
}

/// The access-only form of `login` (`.credentials.json`): it must hold an
/// OAuth login with an access token.
pub(super) fn access_only(login: &Value) -> Result<Value, KindError> {
    let has_access = login
        .pointer("/claudeAiOauth/accessToken")
        .and_then(Value::as_str)
        .is_some_and(|token| !token.is_empty());
    if !has_access {
        return Err(KindError::Credentials);
    }
    let mut login = login.clone();
    strip(&mut login);
    let oauth = login
        .get_mut(OAUTH)
        .and_then(Value::as_object_mut)
        .ok_or(KindError::Credentials)?;
    oauth.insert("refreshToken".into(), json!(OWNER_MANAGED));
    if let Some(expiry) = oauth.get("expiresAt").and_then(Value::as_u64) {
        oauth.insert(
            "expiresAt".into(),
            json!(expiry.saturating_add(EXPIRY_PUSH_MS)),
        );
    }
    Ok(login)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sentinel_replaces_the_refresh_token_and_the_expiry_moves_a_day() {
        let login = json!({"claudeAiOauth": {"accessToken": "synthetic-access",
            "refreshToken": "synthetic-refresh", "expiresAt": 1000u64,
            "scopes": ["user:inference"], "subscriptionType": "synthetic"},
            "mcpOAuth": {"server": {"refresh_token": "synthetic-mcp-refresh",
            "accessToken": "synthetic-mcp-access"}}});
        let out = access_only(&login).unwrap();
        assert_eq!(out["claudeAiOauth"]["refreshToken"], OWNER_MANAGED);
        assert_eq!(out["claudeAiOauth"]["expiresAt"], 86_401_000u64);
        assert_eq!(out["claudeAiOauth"]["accessToken"], "synthetic-access");
        assert_eq!(out["claudeAiOauth"]["scopes"], json!(["user:inference"]));
        assert!(out["mcpOAuth"]["server"].get("refresh_token").is_none());
        assert_eq!(
            out["mcpOAuth"]["server"]["accessToken"],
            "synthetic-mcp-access"
        );
        assert!(!out.to_string().contains("synthetic-refresh"));
        // Without an expiry none is invented.
        let bare = json!({"claudeAiOauth": {"accessToken": "synthetic-access"}});
        assert!(
            access_only(&bare).unwrap()["claudeAiOauth"]
                .get("expiresAt")
                .is_none()
        );
    }

    #[test]
    fn anything_but_an_oauth_login_is_refused() {
        for login in [
            json!({}),
            json!({"claudeAiOauth": {"refreshToken": "synthetic-refresh"}}),
            json!({"claudeAiOauth": {"accessToken": ""}}),
            json!({"claudeAiOauth": "synthetic"}),
            json!([1, 2]),
        ] {
            assert_eq!(access_only(&login), Err(KindError::Credentials), "{login}");
        }
    }
}
