//! The `claude` account kind. Facts are in `manifest.toml`; this module
//! implements what the manifest names: `claude-sentinel` (`creds.rs`),
//! `claude-usage-v1` (`screen.rs`, with `reset.rs`), `claude-limit-v1`
//! (`limit.rs`), transcript limit entries (`transcript.rs`) and launch
//! arguments (`args.rs`).
use crate::{AccountKind, Result, common};
use aswap_core::{
    IdentityHash, LaunchConstraints, Manifest, RunEvent, Screen, ScreenRead, Secret, SessionId,
};
use serde_json::Value;
use std::{ffi::OsString, path::Path, time::SystemTime};

mod args;
pub mod creds;
mod limit;
mod reset;
mod screen;
mod transcript;

#[cfg(test)]
mod tests;

struct Claude {
    manifest: Manifest,
}

/// The kind, for the registry.
pub(crate) fn kind() -> Box<dyn AccountKind> {
    let manifest = common::manifest(include_str!("manifest.toml"));
    // The manifest names what this module implements.
    assert_eq!(manifest.credentials.access_only, creds::ID);
    assert_eq!(manifest.usage.parser, screen::ID);
    assert_eq!(manifest.run.limit_screen, limit::ID);
    Box::new(Claude { manifest })
}

impl AccountKind for Claude {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    /// The account in its organization (`.claude.json` `oauthAccount`),
    /// only when the login names the account.
    fn identity(&self, creds: &Secret, account_config: Option<&Value>) -> Option<IdentityHash> {
        let creds = common::creds_json(creds).unwrap_or(Value::Null);
        common::identity(&self.manifest, &creds, account_config)
    }
    fn expires_at(&self, creds: &Secret) -> Option<u64> {
        common::expires_at(
            &self.manifest.credentials.expiry,
            &common::creds_json(creds).ok()?,
        )
    }
    fn access_only(&self, creds: &Secret) -> Result<Secret> {
        common::json_creds(&creds::access_only(&common::creds_json(creds)?)?)
    }
    fn read_usage(&self, screen: &Screen, now: u64) -> ScreenRead {
        screen::read_usage(screen, now, common::login_required(&self.manifest, screen))
    }
    fn classify(&self, screen: &Screen) -> Vec<RunEvent> {
        limit::classify(screen, common::idle(&self.manifest, screen))
    }
    fn transcript_event(&self, entry: &Value, since: SystemTime) -> Option<RunEvent> {
        transcript::event(entry, since)
    }
    fn resume_args(&self, session: &SessionId, original: &[OsString]) -> Result<Vec<OsString>> {
        args::resume_args(session, original)
    }
    fn check_launch(&self, args: &[OsString], _home: &Path) -> Result<LaunchConstraints> {
        common::refuse_args(&self.manifest, args)?;
        Ok(args::launch_constraints(args))
    }
}
