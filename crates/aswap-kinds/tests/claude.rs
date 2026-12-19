//! The claude kind through the registry (spec section 14, tier 2):
//! access_only property, identity hashing, expiry, launch checks.
mod support;

use aswap_core::{KindError, KindId, Secret, SessionId};
use aswap_kinds::{AccountKind, claude::creds::OWNER_MANAGED, registry};
use aswap_testkit::creds::{email, token};
use serde_json::{Value, json};
use std::{ffi::OsString, path::Path};
use support::{Rng, check_access_only};

fn claude() -> &'static dyn AccountKind {
    registry()
        .get(&KindId::new("claude").unwrap())
        .expect("claude is registered")
}

fn secret(value: &Value) -> Secret {
    Secret::new(serde_json::to_vec(value).unwrap())
}

/// A synthetic `.credentials.json`, with its refresh token from `rng`.
fn login(rng: &mut Rng) -> Value {
    let mut oauth = json!({
        "accessToken": token("access", rng.next()),
        "refreshToken": rng.refresh_secret(),
        "expiresAt": 4_000_000_000_000u64 + rng.below(1 << 30),
        "scopes": ["user:inference", "user:profile"],
    });
    if rng.chance(2) {
        oauth["subscriptionType"] = json!("synthetic");
    }
    let mut login = json!({ "claudeAiOauth": oauth });
    if rng.chance(3) {
        login["mcpOAuth"] = json!({ "synthetic-server": {
            "accessToken": token("mcp", rng.next()),
            "refreshToken": rng.refresh_secret(),
        }});
    }
    login
}

#[test]
fn access_only_never_carries_a_refresh_token() {
    check_access_only(claude(), 500, &[OWNER_MANAGED], login);
}

#[test]
fn access_only_keeps_the_access_token_and_refuses_other_files() {
    let mut rng = Rng::new(1);
    let original = login(&mut rng);
    let out: Value =
        serde_json::from_slice(claude().access_only(&secret(&original)).unwrap().expose()).unwrap();
    assert_eq!(
        out["claudeAiOauth"]["accessToken"],
        original["claudeAiOauth"]["accessToken"]
    );
    assert_eq!(out["claudeAiOauth"]["refreshToken"], OWNER_MANAGED);
    assert_eq!(
        claude().expires_at(&secret(&out)),
        claude()
            .expires_at(&secret(&original))
            .map(|at| at + 86_400)
    );
    for bad in [b"not json".to_vec(), b"{}".to_vec()] {
        assert_eq!(
            claude().access_only(&Secret::new(bad)).unwrap_err(),
            KindError::Credentials
        );
    }
}

#[test]
fn expiry_is_the_oauth_expiry_in_seconds() {
    let creds =
        json!({"claudeAiOauth": {"accessToken": "synthetic-a", "expiresAt": 4_000_000_000_123u64}});
    assert_eq!(claude().expires_at(&secret(&creds)), Some(4_000_000_000));
    assert_eq!(claude().expires_at(&secret(&json!({}))), None);
    assert_eq!(claude().expires_at(&Secret::new(b"{".to_vec())), None);
}

/// A synthetic `.claude.json` naming the account.
fn config(account: &str, organization: Option<&str>) -> Value {
    let mut oauth = json!({ "accountUuid": account, "emailAddress": email(account) });
    if let Some(org) = organization {
        oauth["organizationUuid"] = json!(org);
    }
    json!({ "oauthAccount": oauth, "hasCompletedOnboarding": true })
}

#[test]
fn identity_is_the_account_in_its_organization() {
    let creds = secret(&login(&mut Rng::new(2)));
    let other_creds = secret(&login(&mut Rng::new(3)));
    let id = |creds: &Secret, config: &Value| claude().identity(creds, Some(config));
    let a = id(&creds, &config("acct-a", Some("org-1"))).unwrap();
    // Aliases: the same account from another login share the hash.
    assert_eq!(
        id(&other_creds, &config("acct-a", Some("org-1"))),
        Some(a.clone())
    );
    assert_ne!(
        id(&creds, &config("acct-a", Some("org-2"))),
        Some(a.clone())
    );
    assert_ne!(
        id(&creds, &config("acct-b", Some("org-1"))),
        Some(a.clone())
    );
    assert!(id(&creds, &config("acct-a", None)).is_some());
    // The email alone never identifies the account.
    let no_account = json!({ "oauthAccount": { "emailAddress": email("x") } });
    assert_eq!(id(&creds, &no_account), None);
    assert_eq!(claude().identity(&creds, None), None);
    // The hash never contains the identity.
    assert!(!a.as_str().contains("acct-a"));
}

#[test]
fn launch_checks_and_resume_through_the_trait() {
    let args = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
    let constraints = claude()
        .check_launch(
            &args(&["--model", "opus", "--verbose"]),
            Path::new("/nonexistent"),
        )
        .unwrap();
    assert_eq!(constraints.model.as_deref(), Some("opus"));
    let session = SessionId::new("0b6f1c3e-1111-4222-8333-944455556666").unwrap();
    assert_eq!(
        claude()
            .resume_args(&session, &args(&["--model", "opus", "a prompt"]))
            .unwrap(),
        args(&["--resume", session.as_str(), "--model", "opus"])
    );
    // The manifest's resume template is what resume_args leads with.
    let m = claude().manifest();
    assert_eq!(m.run.resume, ["--resume", "{session}"]);
}
