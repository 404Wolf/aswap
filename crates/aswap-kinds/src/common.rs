//! Helpers every kind may use: manifest loading, credential JSON, expiry
//! and identity from the manifest's pointers, screen patterns and argument
//! refusals. Provider-neutral: what is provider-specific comes from the
//! manifest or the caller.
use aswap_core::{
    IdentityHash, KindError, Manifest, Screen, Secret,
    manifest::{Expiry, ExpiryUnit},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
use std::ffi::OsString;

/// A kind's embedded manifest. A bad one is a build defect: the registry
/// test parses every manifest.
pub fn manifest(text: &str) -> Manifest {
    match Manifest::parse(text) {
        Ok(manifest) => manifest,
        Err(error) => panic!("embedded {error}"),
    }
}

/// Credentials as JSON.
pub fn creds_json(creds: &Secret) -> Result<Value, KindError> {
    serde_json::from_slice(creds.expose()).map_err(|_| KindError::Credentials)
}

/// JSON back into credential bytes.
pub fn json_creds(value: &Value) -> Result<Secret, KindError> {
    serde_json::to_vec(value)
        .map(Secret::new)
        .map_err(|_| KindError::Credentials)
}

/// The claims of a JWT (`a.b.c`), if it decodes.
pub fn jwt_claims(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The expiry the manifest's `credentials.expiry` points at, in Unix
/// seconds.
pub fn expires_at(expiry: &Expiry, creds: &Value) -> Option<u64> {
    let value = creds.pointer(&expiry.pointer)?;
    match expiry.unit {
        ExpiryUnit::Ms => value.as_u64().map(|ms| ms / 1000),
        ExpiryUnit::S => value.as_u64(),
        ExpiryUnit::JwtExp => jwt_claims(value.as_str()?)?.get("exp")?.as_u64(),
        ExpiryUnit::Rfc3339 => {
            let at = chrono::DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
            u64::try_from(at.timestamp()).ok()
        }
    }
}

/// A pointer's value as identity text: a nonempty string, or a number.
fn identity_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The identity hash from the manifest's `credentials.identity` pointers,
/// each looked up in the credentials, then in the account config. The
/// first pointer names the account and is required; the others (such as
/// an organization) count as empty when missing. The hash is SHA-256 over
/// the kind id and the values, so equal logins of one kind hash alike and
/// no kind's hash equals another's.
pub fn identity(
    manifest: &Manifest,
    creds: &Value,
    account_config: Option<&Value>,
) -> Option<IdentityHash> {
    let lookup = |pointer: &String| {
        creds
            .pointer(pointer)
            .and_then(identity_text)
            .or_else(|| account_config?.pointer(pointer).and_then(identity_text))
    };
    let (first, rest) = manifest.credentials.identity.split_first()?;
    let mut key = manifest.kind.id.as_str().to_owned();
    for value in
        std::iter::once(lookup(first)?).chain(rest.iter().map(|p| lookup(p).unwrap_or_default()))
    {
        key.push('\0');
        key.push_str(&value);
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
    let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    IdentityHash::new(hex).ok()
}

/// Whether the screen asks for a login (the manifest's
/// `harness.login_required`).
pub fn login_required(manifest: &Manifest, screen: &Screen) -> bool {
    manifest
        .harness
        .login_required
        .iter()
        .any(|p| screen.matches(p.regex()))
}

/// Whether the screen shows the idle prompt (the manifest's `run.idle`).
pub fn idle(manifest: &Manifest, screen: &Screen) -> bool {
    manifest
        .run
        .idle
        .any
        .iter()
        .any(|p| screen.matches(p.regex()))
}

/// Refuses an argument the manifest's `run.refuse_args` lists, as itself
/// or as `--flag=value`.
pub fn refuse_args(manifest: &Manifest, args: &[OsString]) -> Result<(), KindError> {
    let refused = |arg: &OsString| {
        let arg = arg.to_string_lossy();
        let key = arg.split_once('=').map_or(arg.as_ref(), |(k, _)| k);
        manifest.run.refuse_args.iter().any(|r| r == key)
    };
    match args.iter().take_while(|a| *a != "--").any(refused) {
        true => Err(KindError::RefusedArg),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fake() -> Manifest {
        manifest(include_str!("../tests/testdata/fake.toml"))
    }

    #[test]
    fn expiry_follows_the_manifest_unit() {
        let creds = json!({"o": {"ms": 1_234_567u64, "s": 99u64,
            "rfc": "2099-01-05T14:00:00.5+01:00", "early": "1960-01-01T00:00:00Z",
            "jwt": format!("h.{}.s", URL_SAFE_NO_PAD.encode(br#"{"exp":77}"#))}});
        let at = |pointer: &str, unit| {
            expires_at(
                &Expiry {
                    pointer: pointer.into(),
                    unit,
                },
                &creds,
            )
        };
        assert_eq!(at("/o/ms", ExpiryUnit::Ms), Some(1234));
        assert_eq!(at("/o/s", ExpiryUnit::S), Some(99));
        assert_eq!(at("/o/jwt", ExpiryUnit::JwtExp), Some(77));
        assert_eq!(at("/o/rfc", ExpiryUnit::Rfc3339), Some(4_071_301_200));
        assert_eq!(at("/o/early", ExpiryUnit::Rfc3339), None);
        assert_eq!(at("/o/s", ExpiryUnit::Rfc3339), None);
        assert_eq!(at("/o/none", ExpiryUnit::S), None);
        assert_eq!(at("/o/s", ExpiryUnit::JwtExp), None);
    }

    #[test]
    fn identity_needs_the_account_and_hashes_by_kind() {
        let m = fake();
        let config = json!({"account": {"uuid": "acct-1", "orgUuid": "org-1"}});
        let a = identity(&m, &json!({}), Some(&config)).unwrap();
        assert_eq!(a.as_str().len(), 64);
        // The same login from the credentials gives the same hash.
        assert_eq!(identity(&m, &config, None), Some(a.clone()));
        let other_org = json!({"account": {"uuid": "acct-1", "orgUuid": "org-2"}});
        assert_ne!(identity(&m, &json!({}), Some(&other_org)), Some(a.clone()));
        let no_org = json!({"account": {"uuid": "acct-1"}});
        assert!(identity(&m, &json!({}), Some(&no_org)).is_some());
        let no_account = json!({"account": {"orgUuid": "org-1", "uuid": ""}});
        assert_eq!(identity(&m, &json!({}), Some(&no_account)), None);
        let mut other_kind = m.clone();
        other_kind.kind.id = aswap_core::KindId::new("fake-two").unwrap();
        assert_ne!(identity(&other_kind, &config, None), Some(a));
    }

    #[test]
    fn refused_args_are_matched_before_the_separator() {
        let mut m = fake();
        m.run.refuse_args = vec!["--home-dir".into()];
        let args = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            refuse_args(&m, &args(&["--home-dir", "x"])),
            Err(KindError::RefusedArg)
        );
        assert_eq!(
            refuse_args(&m, &args(&["--home-dir=x"])),
            Err(KindError::RefusedArg)
        );
        assert_eq!(refuse_args(&m, &args(&["--", "--home-dir"])), Ok(()));
        assert_eq!(refuse_args(&m, &args(&["--other"])), Ok(()));
    }

    #[test]
    fn screens_are_matched_against_manifest_patterns() {
        let m = fake();
        assert!(login_required(
            &m,
            &Screen::new(40, 3, ["", "Please log in"])
        ));
        assert!(!login_required(&m, &Screen::new(40, 3, ["ready"])));
        assert!(idle(&m, &Screen::new(40, 3, ["", "> "])));
        assert!(!idle(&m, &Screen::new(40, 3, ["> typing"])));
        let creds = json!({"a": 1});
        assert_eq!(creds_json(&json_creds(&creds).unwrap()).unwrap(), creds);
        assert_eq!(
            creds_json(&Secret::new(b"{".to_vec())),
            Err(KindError::Credentials)
        );
    }
}
