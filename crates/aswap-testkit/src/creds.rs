//! Synthetic credentials for tests: never real, recognisable at a glance.
//!
//! Tokens start with `synthetic-` (the repository's secret scanner allows
//! that prefix), emails use the reserved `example.invalid` domain, and JWTs
//! are unsigned (`alg: none`) with a fixed fake signature.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

/// Reserved domain for synthetic addresses (RFC 2606).
pub const EMAIL_DOMAIN: &str = "example.invalid";

/// The fixed, meaningless signature segment of every fake JWT.
pub const FAKE_SIGNATURE: &str = "synthetic-signature";

/// `<label>@example.invalid`, with the label reduced to `[a-z0-9.-]`.
pub fn email(label: &str) -> String {
    let local: String = label
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let local = if local.is_empty() {
        "user".to_owned()
    } else {
        local
    };
    format!("{local}@{EMAIL_DOMAIN}")
}

/// A deterministic opaque token: `synthetic-<kind>-<16 hex digits>`.
pub fn token(kind: &str, seed: u64) -> String {
    // SplitMix64: spreads small seeds over all digits.
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    format!("synthetic-{kind}-{z:016x}")
}

/// An unsigned JWT carrying `claims`.
pub fn jwt(claims: &Value) -> String {
    let header = json!({ "alg": "none", "typ": "JWT" });
    let encode = |value: &Value| URL_SAFE_NO_PAD.encode(value.to_string());
    format!("{}.{}.{FAKE_SIGNATURE}", encode(&header), encode(claims))
}

/// A JWT for a synthetic subject and email that expires at `exp` (Unix
/// seconds).
pub fn jwt_for(subject: &str, exp: i64) -> String {
    jwt(&json!({
        "sub": subject,
        "email": email(subject),
        "exp": exp,
        "iat": exp - 3600,
        "synthetic": true,
    }))
}

/// The claims of a JWT made by this module (or any `a.b.c` JWT), for
/// assertions. None if it does not decode.
pub fn claims(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_is_reserved_domain() {
        assert_eq!(
            email("Work Account"),
            format!("work-account@{EMAIL_DOMAIN}")
        );
        assert_eq!(email(""), format!("user@{EMAIL_DOMAIN}"));
    }

    #[test]
    fn tokens_are_deterministic_and_distinct() {
        assert_eq!(token("access", 1), token("access", 1));
        assert_ne!(token("access", 1), token("access", 2));
        assert!(token("refresh", 7).starts_with("synthetic-refresh-"));
    }

    #[test]
    fn jwt_round_trips() {
        let jwt = jwt_for("alice", 2_000_000_000);
        assert_eq!(jwt.split('.').count(), 3);
        let claims = claims(&jwt).unwrap();
        assert_eq!(claims["sub"], "alice");
        assert_eq!(claims["exp"], 2_000_000_000);
        assert!(claims["email"].as_str().unwrap().ends_with(EMAIL_DOMAIN));
    }
}
