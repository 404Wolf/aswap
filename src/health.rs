//! `aswap health`: whether this host's Claude and Codex logins are being
//! kept usable, read from local files only (no network, no refresh).
//!
//! A host fails the check when a login was refused by its provider (HTTP 401
//! or 403, a revoked refresh token), when an access token has expired (on the
//! refresh owner that means refresh has stalled; on a follower, sync has),
//! when the owner's token refresh keeps failing or cannot run at all (the
//! legacy fence disables it, or the profile holds no refresh token).
//! Reports name accounts by provider and label only: never a token.
use crate::{
    Result,
    provider::Provider,
    store::{self, Account, Store},
    usage::Cached,
};
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub provider: Provider,
    pub label: String,
    /// A stable slug: `refresh-disabled-by-legacy-fence`, `auth-rejected`,
    /// `access-token-expired`, `refresh-failing`, `no-refresh-token`,
    /// `login-unreadable`.
    pub problem: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AccountHealth {
    pub provider: Provider,
    pub label: String,
    /// When the saved access token expires (Unix seconds), if it says.
    pub expires_at: Option<u64>,
    pub healthy: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub healthy: bool,
    /// `owner`, `follower` or `off`: this host's refresh role.
    pub role: &'static str,
    /// Whether this store may refresh tokens itself (owner, unfenced).
    pub refresh_enabled: bool,
    pub accounts: Vec<AccountHealth>,
    pub problems: Vec<Problem>,
    pub checked_at: u64,
}

impl Report {
    pub fn text(&self) -> String {
        let mut lines = vec![format!(
            "aswap health: {} ({} host, refresh {}, {} account{})",
            if self.healthy { "OK" } else { "UNHEALTHY" },
            self.role,
            if self.refresh_enabled {
                "enabled"
            } else {
                "disabled"
            },
            self.accounts.len(),
            if self.accounts.len() == 1 { "" } else { "s" }
        )];
        for p in &self.problems {
            let mut line = format!("  {}:{} {}", p.provider, p.label, p.problem);
            if let Some(status) = p.http_status {
                line.push_str(&format!(" (HTTP {status})"));
            }
            if let Some(detail) = &p.detail {
                line.push_str(&format!(": {detail}"));
            }
            lines.push(line);
        }
        lines.join("\n")
    }
}

/// Errors of a usage read that mean the provider refused this login.
fn rejected(cached: &Cached) -> Option<Option<u16>> {
    let status = cached.http_status.filter(|s| matches!(s, 401 | 403));
    let error = cached.error.as_deref()?;
    let refused = matches!(
        error,
        "http-401"
            | "http-403"
            | "refresh-http-401"
            | "refresh-http-403"
            | "refresh-invalid-grant"
            | "claude-login-expired"
    ) || status.is_some();
    refused.then(|| {
        status.or(match error {
            "http-401" | "refresh-http-401" => Some(401),
            "http-403" | "refresh-http-403" => Some(403),
            _ => None,
        })
    })
}

fn refresh_token(provider: Provider, auth: &Value) -> Option<&str> {
    let path = match provider {
        Provider::Claude => "/claudeAiOauth/refreshToken",
        _ => "/tokens/refresh_token",
    };
    auth.pointer(path)
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty() && *t != crate::refresh::OWNER_MANAGED)
}

/// An OAuth login, as opposed to an API key, which never expires here.
fn oauth(provider: Provider, auth: &Value) -> bool {
    match provider {
        Provider::Claude => auth.get("claudeAiOauth").is_some(),
        _ => auth.pointer("/tokens/access_token").is_some(),
    }
}

/// Checks every Claude and Codex account of `store` (or of one provider).
pub fn check(store: &Store, provider: Option<Provider>, at: u64) -> Result<Report> {
    if provider == Some(Provider::Agy) {
        return Err(crate::Error(
            "aswap health checks Claude and Codex logins; agy renews its own",
        ));
    }
    let settings = crate::coordination::settings(store)?;
    let role = if settings.host.is_some() {
        "follower"
    } else if settings.owner {
        "owner"
    } else {
        "off"
    };
    let owner = role == "owner";
    let fenced = store.legacy_compatibility();
    let mut problems = Vec::new();
    let mut accounts = Vec::new();
    let state = store.load()?;
    let selected: Vec<&Account> = state
        .accounts
        .iter()
        .filter(|a| a.provider != Provider::Agy)
        .filter(|a| provider.is_none_or(|p| p == a.provider))
        .collect();
    if owner && fenced && !selected.is_empty() {
        problems.push(Problem {
            provider: selected[0].provider,
            label: "*".into(),
            problem: "refresh-disabled-by-legacy-fence",
            http_status: None,
            detail: Some(
                "this refresh owner's account root is fenced for older aswap binaries, so \
                 nothing refreshes its tokens; set legacy_fence = false (or \
                 ASWAP_AGY_LEGACY_FENCE=off) once no pre-Agy aswap shares the root"
                    .into(),
            ),
        });
    }
    for account in selected {
        let before = problems.len();
        let mut push = |problem: &'static str, http_status: Option<u16>, detail: Option<String>| {
            problems.push(Problem {
                provider: account.provider,
                label: account.label.clone(),
                problem,
                http_status,
                detail,
            })
        };
        let profile = store.profile(account.provider, &account.label)?;
        let auth: Option<Value> =
            store::json_read(&profile.join(account.provider.auth_file())).ok();
        let mut expires_at = None;
        match &auth {
            None => push("login-unreadable", None, None),
            Some(auth) => {
                expires_at = crate::refresh::expires_at(account.provider, auth);
                if let Some(expiry) = expires_at.filter(|e| *e <= at) {
                    push(
                        "access-token-expired",
                        None,
                        Some(format!(
                            "expired {}s ago; {} has not renewed it",
                            at - expiry,
                            if owner {
                                "refresh"
                            } else {
                                "sync from the owner"
                            }
                        )),
                    );
                }
                if owner
                    && oauth(account.provider, auth)
                    && refresh_token(account.provider, auth).is_none()
                {
                    push(
                        "no-refresh-token",
                        None,
                        Some("the owner's profile holds no refresh token".into()),
                    );
                }
            }
        }
        let cache = profile.join("usage-cache.json");
        if cache.exists()
            && let Ok(cached) = store::json_read::<Cached>(&cache)
            && let Some(status) = rejected(&cached)
        {
            push("auth-rejected", status, cached.error.clone());
        }
        if owner && auth.is_some() {
            let identity = crate::identity::read(account.provider, &profile).unwrap_or_default();
            let key = identity.lock_key().unwrap_or_else(|| account.label.clone());
            let gate = store
                .root
                .join(format!("{}-{key}.refresh-backoff.json", account.provider));
            // One failed attempt is routine (a network blip, retried within
            // minutes); it is a problem once it repeats or the token is
            // about to run out while refresh fails.
            let near_expiry =
                expires_at.is_none_or(|e| e <= at.saturating_add(crate::refresh::MARGIN));
            if let Ok(backoff) = store::json_read::<Value>(&gate)
                && let Some(failures) = backoff["failures"]
                    .as_u64()
                    .filter(|f| *f >= 2 || (*f >= 1 && near_expiry))
            {
                push(
                    "refresh-failing",
                    None,
                    Some(format!("{failures} token refresh failure(s) in a row")),
                );
            }
        }
        accounts.push(AccountHealth {
            provider: account.provider,
            label: account.label.clone(),
            expires_at,
            healthy: problems.len() == before,
        });
    }
    Ok(Report {
        healthy: problems.is_empty(),
        role,
        refresh_enabled: owner && !fenced,
        accounts,
        problems,
        checked_at: at,
    })
}
