//! The shared helpers check what they claim, on a synthetic kind.
mod support;

use aswap_core::{
    IdentityHash, LaunchConstraints, Manifest, RunEvent, Screen, ScreenRead, Secret, SessionId,
};
use aswap_kinds::{AccountKind, Result, common};
use serde_json::{Value, json};
use std::{ffi::OsString, path::Path};
use support::{Rng, check_access_only};

/// A synthetic kind whose `access_only` either strips refresh fields or
/// (`leaky`) keeps them.
struct Fake {
    manifest: Manifest,
    leaky: bool,
}
fn fake(leaky: bool) -> Fake {
    Fake {
        manifest: common::manifest(include_str!("testdata/fake.toml")),
        leaky,
    }
}
fn strip(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|k, _| !support::refresh_key(k));
            map.values_mut().for_each(strip);
        }
        Value::Array(items) => items.iter_mut().for_each(strip),
        _ => {}
    }
}
impl AccountKind for Fake {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn identity(&self, creds: &Secret, config: Option<&Value>) -> Option<IdentityHash> {
        common::identity(&self.manifest, &common::creds_json(creds).ok()?, config)
    }
    fn expires_at(&self, creds: &Secret) -> Option<u64> {
        common::expires_at(
            &self.manifest.credentials.expiry,
            &common::creds_json(creds).ok()?,
        )
    }
    fn access_only(&self, creds: &Secret) -> Result<Secret> {
        let mut login = common::creds_json(creds)?;
        if !self.leaky {
            strip(&mut login);
            login["fakeOauth"]["refreshToken"] = json!("public-sentinel");
        }
        common::json_creds(&login)
    }
    fn read_usage(&self, _: &Screen, _: u64) -> ScreenRead {
        ScreenRead::Unrecognized
    }
    fn classify(&self, _: &Screen) -> Vec<RunEvent> {
        Vec::new()
    }
    fn resume_args(&self, _: &SessionId, _: &[OsString]) -> Result<Vec<OsString>> {
        Ok(Vec::new())
    }
    fn check_launch(&self, _: &[OsString], _: &Path) -> Result<LaunchConstraints> {
        Ok(LaunchConstraints::default())
    }
}

fn login(rng: &mut Rng) -> Value {
    json!({"fakeOauth": {"accessToken": rng.value(), "refreshToken": rng.refresh_secret(),
        "expiresAt": rng.below(1 << 40)}})
}

#[test]
fn a_stripping_access_only_passes_the_property() {
    assert_eq!(
        check_access_only(&fake(false), 200, &["public-sentinel"], login),
        200
    );
}

#[test]
#[should_panic(expected = "a refresh secret survived access_only")]
fn a_leaky_access_only_fails_the_property() {
    check_access_only(&fake(true), 20, &[], login);
}

#[test]
#[should_panic(expected = "left with a value")]
fn an_unlisted_sentinel_fails_the_property() {
    check_access_only(&fake(false), 20, &[], login);
}

#[test]
fn salting_reaches_nested_objects_and_arrays() {
    let mut nested_hits = 0;
    for seed in 0..50 {
        let mut rng = Rng::new(seed);
        let mut value = json!({"a": {"b": [{"c": {}}]}});
        support::salt(&mut value, &mut rng, 0);
        let text = value.to_string();
        assert!(rng.secrets.iter().all(|s| text.contains(s.as_str())));
        let nested = value["a"]["b"][0]["c"].as_object().unwrap();
        nested_hits += usize::from(nested.keys().any(|k| support::refresh_key(k)));
    }
    assert!(nested_hits > 10, "{nested_hits}");
}

#[test]
fn rendering_wraps_at_words_and_scrolls() {
    let screen = support::render("  alpha beta gamma\nshort", 12, 4);
    let lines: Vec<&str> = screen.lines().collect();
    assert_eq!(lines, ["  alpha beta", "  gamma", "short", ""]);
    let long = support::render("abcdefghijkl", 5, 2);
    assert_eq!(long.lines().collect::<Vec<_>>(), ["fghij", "kl"]);
    let scrolled = support::render("1\n2\n3", 5, 2);
    assert_eq!(scrolled.lines().collect::<Vec<_>>(), ["2", "3"]);
}
