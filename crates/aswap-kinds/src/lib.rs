//! aswap account kinds: the only crate that names a provider.
//!
//! Each kind lives in `kinds/<kind>/` (docs/ASWAPD-DESIGN.md, sections 3
//! and 4): its `manifest.toml` (embedded, validated by a test), a `mod.rs`
//! implementing [`AccountKind`], and the code its manifest names (screen
//! parsers, the `access_only` transform). [`registry`] lists every kind.
//!
//! Adding a kind = a `kinds/<kind>/` directory, goldens under
//! `tests/screens/<kind>/`, and its two lines in [`KINDS`] below. Nothing
//! else names it.
//!
//! Nothing here does I/O: kinds see bytes, JSON values and screens that
//! their callers read.
use aswap_core::{
    IdentityHash, KindError, KindId, LaunchConstraints, Manifest, RunEvent, Screen, ScreenRead,
    Secret, SessionId,
};
use serde_json::Value;
use std::{ffi::OsString, path::Path, sync::OnceLock, time::SystemTime};

pub mod common;

#[path = "../kinds/claude/mod.rs"]
pub mod claude;

pub type Result<T, E = KindError> = std::result::Result<T, E>;

/// One account kind: the facts in its manifest, and the behaviour that
/// needs code (spec section 4).
pub trait AccountKind: Send + Sync + 'static {
    fn manifest(&self) -> &Manifest;
    /// The login's identity hash (aliases of one login share it); none when
    /// the login does not name its account with authority.
    fn identity(&self, creds: &Secret, account_config: Option<&Value>) -> Option<IdentityHash>;
    /// When the access token expires (Unix seconds), if the credentials say.
    fn expires_at(&self, creds: &Secret) -> Option<u64>;
    /// The credentials as a client may hold them: no refresh-capable field
    /// survives (the manifest's `credentials.access_only` names the
    /// transform).
    fn access_only(&self, creds: &Secret) -> Result<Secret>;
    /// Reads a usage screen (the manifest's `usage.parser`) at Unix time
    /// `now`.
    fn read_usage(&self, screen: &Screen, now: u64) -> ScreenRead;
    /// What a run's screen shows (the manifest's `run.limit_screen`): limit
    /// notices, expired login, model rejection, idle prompt. Redraw guards
    /// and corroboration are the supervisor's.
    fn classify(&self, screen: &Screen) -> Vec<RunEvent>;
    /// What one session transcript entry records at or after `since`.
    fn transcript_event(&self, _entry: &Value, _since: SystemTime) -> Option<RunEvent> {
        None
    }
    /// The arguments that resume `session`, keeping what `original` set for
    /// every run (options) and dropping what it said once (a prompt, a
    /// session choice).
    fn resume_args(&self, session: &SessionId, original: &[OsString]) -> Result<Vec<OsString>>;
    /// Refused arguments, and what the launch asks of its account.
    fn check_launch(&self, args: &[OsString], home: &Path) -> Result<LaunchConstraints>;
}

/// Every kind's constructor. One line per kind (with its `#[path]` module
/// above).
const KINDS: &[fn() -> Box<dyn AccountKind>] = &[claude::kind];

/// All account kinds, in [`KINDS`] order.
pub struct Registry {
    kinds: Vec<Box<dyn AccountKind>>,
}
impl Registry {
    pub fn get(&self, id: &KindId) -> Option<&dyn AccountKind> {
        self.iter().find(|kind| &kind.manifest().kind.id == id)
    }
    pub fn iter(&self) -> impl Iterator<Item = &dyn AccountKind> {
        self.kinds.iter().map(|kind| &**kind)
    }
    pub fn ids(&self) -> impl Iterator<Item = &KindId> {
        self.iter().map(|kind| &kind.manifest().kind.id)
    }
}

/// The registry, built once.
pub fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| Registry {
        kinds: KINDS.iter().map(|make| make()).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_unique_and_their_manifests_valid() {
        let registry = registry();
        let ids: Vec<_> = registry.ids().cloned().collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(ids.len(), unique.len(), "duplicate kind ids");
        assert_eq!(ids.len(), KINDS.len());
        for kind in registry.iter() {
            let manifest = kind.manifest();
            manifest.validate().unwrap();
            assert!(registry.get(&manifest.kind.id).is_some());
        }
    }
}
