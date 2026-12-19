//! Identifiers and the account record.
use serde::{Deserialize, Serialize};
use std::fmt;

/// Why an identifier was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdError {
    Empty,
    TooLong,
    /// A character outside the identifier's alphabet.
    Character,
}
impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "empty",
            Self::TooLong => "too long",
            Self::Character => "invalid character",
        })
    }
}
impl std::error::Error for IdError {}

/// An account kind's id, as its manifest's `kind.id` names it: lowercase
/// ASCII letters, digits and `-`, starting with a letter, at most 32 bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct KindId(String);
impl KindId {
    pub const MAX: usize = 32;
    pub fn new(id: impl Into<String>) -> Result<Self, IdError> {
        let id = id.into();
        let first = id.bytes().next().ok_or(IdError::Empty)?;
        if id.len() > Self::MAX {
            return Err(IdError::TooLong);
        }
        let ok = first.is_ascii_lowercase()
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !ok {
            return Err(IdError::Character);
        }
        Ok(Self(id))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for KindId {
    type Error = IdError;
    fn try_from(id: String) -> Result<Self, IdError> {
        Self::new(id)
    }
}
impl From<KindId> for String {
    fn from(id: KindId) -> Self {
        id.0
    }
}
impl fmt::Display for KindId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Checks an opaque id: ASCII letters, digits and `-_.:`, at most `max` bytes.
fn opaque(id: &str, max: usize) -> Result<(), IdError> {
    if id.is_empty() {
        return Err(IdError::Empty);
    }
    if id.len() > max {
        return Err(IdError::TooLong);
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    {
        return Err(IdError::Character);
    }
    Ok(())
}

/// An account's stable id (the hub assigns a UUID). Local directories are
/// keyed by it, so a rename never moves anything: it is therefore a safe
/// path component, ASCII letters, digits and `-` only, starting with a
/// letter or digit (never `.`, `..` or a separator).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AccountId(String);
impl AccountId {
    pub const MAX: usize = 64;
    pub fn new(id: impl Into<String>) -> Result<Self, IdError> {
        let id = id.into();
        opaque(&id, Self::MAX)?;
        let ok = id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric());
        if !ok {
            return Err(IdError::Character);
        }
        Ok(Self(id))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for AccountId {
    type Error = IdError;
    fn try_from(id: String) -> Result<Self, IdError> {
        Self::new(id)
    }
}
impl From<AccountId> for String {
    fn from(id: AccountId) -> Self {
        id.0
    }
}
impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A one-way hash of a login's identity (as the kind computes it): aliases
/// of one login share it, and with it their quota, usage and limits. Never
/// the identity itself.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct IdentityHash(String);
impl IdentityHash {
    pub const MAX: usize = 128;
    pub fn new(hash: impl Into<String>) -> Result<Self, IdError> {
        let hash = hash.into();
        opaque(&hash, Self::MAX)?;
        Ok(Self(hash))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for IdentityHash {
    type Error = IdError;
    fn try_from(hash: String) -> Result<Self, IdError> {
        Self::new(hash)
    }
}
impl From<IdentityHash> for String {
    fn from(hash: IdentityHash) -> Self {
        hash.0
    }
}

/// An account's lifecycle state, as the hub stores it.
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
    /// The stored text of this state (as serde writes it).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Login => "login",
            Self::NeedsLogin => "needs_login",
            Self::Disabled => "disabled",
        }
    }
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == text)
    }
}

/// One account: a login of one kind, under a user-chosen label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: AccountId,
    pub kind: KindId,
    pub label: String,
    /// None until the login names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<IdentityHash>,
    /// Reserved accounts are chosen only by a run pinned to them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reserved: bool,
}
impl Account {
    /// Whether automatic selection may use this account for a run pinned
    /// to `pinned` (if any): a reserved account only for its own pin.
    pub fn allowed(&self, pinned: Option<&AccountId>) -> bool {
        pinned == Some(&self.id) || !self.reserved
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_ids_are_lowercase_words() {
        for good in ["fake", "fake-2", "a"] {
            assert!(KindId::new(good).is_ok(), "{good}");
        }
        assert_eq!(KindId::new(""), Err(IdError::Empty));
        for bad in ["Fake", "2fake", "-x", "fa ke", "fake_kind", "fake/kind"] {
            assert_eq!(KindId::new(bad), Err(IdError::Character), "{bad}");
        }
        assert_eq!(KindId::new("a".repeat(33)), Err(IdError::TooLong));
        let parsed: Result<KindId, _> = serde_json::from_str("\"Bad\"");
        assert!(parsed.is_err());
    }

    #[test]
    fn account_ids_and_identity_hashes_are_opaque_safe_text() {
        assert!(AccountId::new("0b6f1c3e-1111-4222-8333-944455556666").is_ok());
        for bad in [
            "a/b", ".", "..", ".hidden", "a.b", "-x", "a_b", "a:b", "a b", "a\\b",
        ] {
            assert_eq!(AccountId::new(bad), Err(IdError::Character), "{bad}");
        }
        assert!(AccountId::new("A-1").is_ok());
        assert!(serde_json::from_str::<AccountId>("\"..\"").is_err());
        assert_eq!(AccountId::new("a".repeat(65)), Err(IdError::TooLong));
        assert!(IdentityHash::new("sha256:abc").is_ok());
        assert_eq!(IdentityHash::new("x y"), Err(IdError::Character));
    }

    #[test]
    fn account_states_serialize_as_their_stored_text() {
        for state in AccountState::ALL {
            let json = serde_json::to_string(&state).unwrap();
            assert_eq!(json, format!("\"{}\"", state.as_str()));
            assert_eq!(AccountState::parse(state.as_str()), Some(state));
        }
        assert_eq!(AccountState::parse("Active"), None);
    }

    #[test]
    fn reserved_accounts_are_allowed_only_for_their_own_pin() {
        let account = Account {
            id: AccountId::new("held").unwrap(),
            kind: KindId::new("fake").unwrap(),
            label: "held".into(),
            identity: None,
            reserved: true,
        };
        assert!(!account.allowed(None));
        assert!(!account.allowed(Some(&AccountId::new("other").unwrap())));
        assert!(account.allowed(Some(&account.id)));
    }
}
