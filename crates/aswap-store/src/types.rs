//! The store's data model: schema v1 (docs/ASWAPD-DESIGN.md, section 5) as
//! Rust rows. Times are Unix seconds.
use crate::{Error, Result};
use aswap_core::{Account, AccountId, IdentityHash, KindId, ReadError, Usage};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// A secret's generation: 0 means "no secret stored yet"; every successful
/// `put_secret` stores `expect + 1`.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Generation(pub u64);
impl Generation {
    /// The generation of an account that has no secret.
    pub const NONE: Self = Self(0);
    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}
impl fmt::Display for Generation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A fixed, machine-readable code (event kinds and codes, block reasons,
/// settings keys): ASCII lowercase letters, digits and `-_.+:`, 1 to 64
/// bytes. Free text (screens, messages, tokens) cannot pass.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Code(String);
impl Code {
    pub const MAX: usize = 64;
    pub fn new(code: impl Into<String>) -> Result<Self> {
        let code = code.into();
        let ok = !code.is_empty()
            && code.len() <= Self::MAX
            && code
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.+:".contains(&b));
        if ok {
            Ok(Self(code))
        } else {
            Err(Error::Invalid("invalid-code"))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for Code {
    type Error = Error;
    fn try_from(code: String) -> Result<Self> {
        Self::new(code)
    }
}
impl From<Code> for String {
    fn from(code: Code) -> Self {
        code.0
    }
}
impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A host's name (a machine's or container's hostname): ASCII letters,
/// digits and `-_.`, 1 to 64 bytes, starting with a letter or digit.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HostName(String);
impl HostName {
    pub const MAX: usize = 64;
    pub fn new(name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        let ok = name.len() <= Self::MAX
            && name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        if ok {
            Ok(Self(name))
        } else {
            Err(Error::Invalid("invalid-host"))
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for HostName {
    type Error = Error;
    fn try_from(name: String) -> Result<Self> {
        Self::new(name)
    }
}
impl From<HostName> for String {
    fn from(name: HostName) -> Self {
        name.0
    }
}
impl fmt::Display for HostName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An account's lifecycle state (`aswap_accounts.state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountState {
    Active,
    /// A login flow is running (`aswapd login`).
    Login,
    NeedsLogin,
    Disabled,
}
impl AccountState {
    pub const ALL: [Self; 4] = [Self::Active, Self::Login, Self::NeedsLogin, Self::Disabled];
    /// The schema's text for this state.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Login => "login",
            Self::NeedsLogin => "needs_login",
            Self::Disabled => "disabled",
        }
    }
    pub fn parse(text: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|s| s.as_str() == text)
            .ok_or(Error::Corrupt)
    }
}

/// What `upsert_account` writes. Accounts are keyed by `(kind, label)`: an
/// upsert of an existing pair updates `identity` and `reserved` and keeps
/// its id and state; a new pair gets a fresh id and starts `needs_login`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSpec {
    pub kind: KindId,
    pub label: String,
    pub identity: Option<IdentityHash>,
    pub reserved: bool,
}
impl AccountSpec {
    /// Labels are user text: 1 to 128 bytes, no control characters.
    pub const MAX_LABEL: usize = 128;
    pub fn check(&self) -> Result<()> {
        let ok = !self.label.is_empty()
            && self.label.len() <= Self::MAX_LABEL
            && !self.label.chars().any(char::is_control);
        if ok {
            Ok(())
        } else {
            Err(Error::Invalid("invalid-label"))
        }
    }
}

/// One stored account (`aswap_accounts`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRow {
    pub id: AccountId,
    pub kind: KindId,
    pub label: String,
    pub identity: Option<IdentityHash>,
    pub reserved: bool,
    pub state: AccountState,
    pub updated_at: u64,
}
impl AccountRow {
    /// The core record of this account.
    pub fn account(&self) -> Account {
        Account {
            id: self.id.clone(),
            kind: self.kind.clone(),
            label: self.label.clone(),
            identity: self.identity.clone(),
            reserved: self.reserved,
        }
    }
}

/// An account's latest usage reading (`aswap_usage`): normalized
/// [`Usage`], never a screen, id or email. `version` is assigned by the
/// store: each `put_usage` stores the previous version plus one (the value
/// passed in is ignored).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageRow {
    pub account: AccountId,
    pub version: u64,
    pub observed_at: Option<u64>,
    pub attempted_at: u64,
    pub body: Option<Usage>,
    pub error_class: Option<ReadError>,
    pub next_poll: Option<u64>,
}
impl UsageRow {
    pub fn check(&self) -> Result<()> {
        match &self.body {
            Some(usage) if usage.check().is_err() => Err(Error::Invalid("invalid-usage")),
            _ => Ok(()),
        }
    }
}

/// Hub settings (`aswap_settings`): code keys to JSON values. `put_settings`
/// replaces the whole map.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Settings(pub BTreeMap<Code, serde_json::Value>);
impl Settings {
    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.0
            .iter()
            .find(|(k, _)| k.as_str() == key)
            .map(|(_, v)| v)
    }
    pub fn set(&mut self, key: &str, value: serde_json::Value) -> Result<()> {
        self.0.insert(Code::new(key)?, value);
        Ok(())
    }
}

/// Which accounts a host may receive and run: `kind:label` globs, deny
/// wins (`aswap_hosts.policy`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
}
impl HostPolicy {
    pub const MAX_PATTERN: usize = 200;
    pub fn check(&self) -> Result<()> {
        let ok = self.allow.iter().chain(&self.deny).all(|p| {
            !p.is_empty() && p.len() <= Self::MAX_PATTERN && !p.chars().any(char::is_control)
        });
        if ok {
            Ok(())
        } else {
            Err(Error::Invalid("invalid-policy"))
        }
    }
}

/// An enrolled host (`aswap_hosts`), keyed by name; `put_host` inserts or
/// replaces the row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRow {
    pub name: HostName,
    /// The host's Noise static public key.
    pub noise_pub: [u8; 32],
    /// May change settings and accounts over the link.
    pub admin: bool,
    pub policy: HostPolicy,
    pub enrolled_at: u64,
    pub last_seen: Option<u64>,
    /// The host's running release.
    pub rev: Option<Code>,
}

/// One audit event (`aswap_events`): fixed codes only. The log keeps the
/// newest events up to the store's cap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub at: u64,
    pub account: Option<AccountId>,
    pub host: Option<HostName>,
    pub kind: Code,
    pub code: Option<Code>,
}

/// An account block (`aswap_blocks`), e.g. a confirmed limit: at most one
/// per account. `put_blocks` replaces the whole set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub account: AccountId,
    pub reason: Code,
    /// None: until lifted.
    pub until: Option<u64>,
    pub since: u64,
}

/// A sealed secret as stored (`aswap_secrets`): ciphertext only. Its
/// `Debug` shows no bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedRow {
    pub generation: Generation,
    pub key_id: String,
    pub nonce: [u8; crate::crypto::NONCE_LEN],
    /// Ciphertext followed by the 16-byte GCM tag.
    pub ciphertext: Vec<u8>,
    pub harvested_at: u64,
}
impl fmt::Debug for SealedRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedRow")
            .field("generation", &self.generation)
            .field("key_id", &self.key_id)
            .field("ciphertext_len", &self.ciphertext.len())
            .field("harvested_at", &self.harvested_at)
            .finish_non_exhaustive()
    }
}

/// The daemon singleton's row (`aswap_daemon`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonRow {
    pub host: HostName,
    pub pid: u32,
    pub rev: String,
    pub started_at: u64,
    pub heartbeat_at: u64,
}
