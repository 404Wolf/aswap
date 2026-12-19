//! aswap token store: the [`TokenStore`] trait, [`FileStore`] (tests and a
//! single machine) and crypto at rest. See docs/ASWAPD-DESIGN.md, section 5.
//!
//! Every implementation must pass [`conformance`]. Secrets are sealed with
//! the hub [`MasterKey`] before they reach any storage; errors are fixed
//! codes ([`Error`]) and never carry values.

pub mod conformance;
pub mod crypto;
mod error;
pub mod file;
mod lease;
mod types;

pub use aswap_core::{AccountState, Secret};
pub use crypto::MasterKey;
pub use error::{Error, Result};
pub use file::FileStore;
pub use lease::{DaemonLease, LeaseGuard};
pub use types::{
    AccountRow, AccountSpec, Block, Code, DaemonRow, Event, Generation, HostName, HostPolicy,
    HostRow, SealedRow, Settings, UsageRow,
};

use aswap_core::AccountId;

/// This build's release, as a daemon lease records it: `ASWAP_REV` at
/// build time (see `build.rs`), else the crate version.
pub const REV: &str = env!("ASWAP_REV");

/// aswapd's store (section 5). Implementations: [`FileStore`] here,
/// `PgStore` (P6b).
pub trait TokenStore: Send + Sync {
    /// Takes the daemon singleton lease for `host`; [`Error::LeaseHeld`]
    /// while another holder lives. Released when the lease drops.
    fn lease_daemon(&self, host: &str) -> Result<DaemonLease>;
    fn accounts(&self) -> Result<Vec<AccountRow>>;
    /// Inserts or updates the account keyed by `(kind, label)`; see
    /// [`AccountSpec`].
    fn upsert_account(&self, a: &AccountSpec) -> Result<AccountId>;
    fn set_state(&self, id: AccountId, s: AccountState) -> Result<()>;
    /// The account's current secret; `None` before the first `put_secret`.
    fn secret(&self, id: AccountId) -> Result<Option<(Generation, Secret)>>;
    /// Compare and swap: stores `s` as generation `expect + 1` if the
    /// stored generation is `expect` ([`Generation::NONE`] when none),
    /// otherwise [`Error::Conflict`].
    fn put_secret(&self, id: AccountId, expect: Generation, s: &Secret) -> Result<Generation>;
    /// Stores the account's latest reading; the store assigns `version`.
    fn put_usage(&self, id: AccountId, u: &UsageRow) -> Result<()>;
    fn usage(&self) -> Result<Vec<UsageRow>>;
    fn settings(&self) -> Result<Settings>;
    /// Replaces every setting.
    fn put_settings(&self, s: &Settings) -> Result<()>;
    fn hosts(&self) -> Result<Vec<HostRow>>;
    /// Inserts or replaces the host named `h.name`.
    fn put_host(&self, h: &HostRow) -> Result<()>;
    /// Appends to the capped audit log (the oldest events go first).
    fn record(&self, e: &Event) -> Result<()>;
    /// The newest `limit` events, oldest first.
    fn events(&self, limit: usize) -> Result<Vec<Event>>;
    /// Replaces the whole set of account blocks.
    fn put_blocks(&self, b: &[Block]) -> Result<()>;
    fn blocks(&self) -> Result<Vec<Block>>;
}

/// The current Unix time in seconds.
pub(crate) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A fresh random (version 4) UUID, as an account id.
pub(crate) fn new_account_id() -> Result<AccountId> {
    let mut b: [u8; 16] = crypto::random()?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = crypto::hex(&b);
    let id = format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    );
    AccountId::new(id).map_err(|_| Error::Corrupt)
}
