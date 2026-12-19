//! Identifiers that only the wire protocol needs (the account and kind ids
//! come from `aswap-core`).
use aswap_core::account::IdError;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Checks an opaque id: ASCII letters, digits and the bytes in `extra`, at
/// most `max` bytes, starting with a letter or digit.
fn check(id: &str, max: usize, extra: &[u8]) -> Result<(), IdError> {
    let first = id.bytes().next().ok_or(IdError::Empty)?;
    if id.len() > max {
        return Err(IdError::TooLong);
    }
    let ok = first.is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b));
    if ok { Ok(()) } else { Err(IdError::Character) }
}

macro_rules! text_id {
    ($(#[$doc:meta])* $name:ident, $max:expr, $extra:expr) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);
        impl $name {
            pub const MAX: usize = $max;
            pub fn new(id: impl Into<String>) -> Result<Self, IdError> {
                let id = id.into();
                check(&id, Self::MAX, $extra)?;
                Ok(Self(id))
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl TryFrom<String> for $name {
            type Error = IdError;
            fn try_from(id: String) -> Result<Self, IdError> {
                Self::new(id)
            }
        }
        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.0
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

text_id!(
    /// One run (`aswap run`) on one host: its lease id. A safe path
    /// component: letters, digits and `-`.
    RunId,
    64,
    b"-"
);
text_id!(
    /// A provider conversation's id, as the run tracks it.
    SessionId,
    128,
    b"-_.:"
);
text_id!(
    /// An enrolled host's name (a machine's or container's hostname).
    HostName,
    64,
    b"-_."
);

/// A credential generation: the hub bumps it on every harvested change.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Generation(pub u64);

/// A request's id, chosen by the side that sends the request and echoed in
/// its reply. Unique per connection, not globally.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct RequestId(pub u64);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_bounded_safe_text() {
        assert!(RunId::new("0b6f1c3e-1111-4222-8333-944455556666").is_ok());
        for bad in ["", "-x", "a/b", "..", "a.b", "a b", "a_b"] {
            assert!(RunId::new(bad).is_err(), "{bad}");
        }
        assert_eq!(RunId::new("a".repeat(65)), Err(IdError::TooLong));
        assert!(SessionId::new("019a-b.c_d:e").is_ok());
        assert!(SessionId::new("a/b").is_err());
        assert!(HostName::new("dev-host.example").is_ok());
        assert!(HostName::new("host:1").is_err());
        assert!(serde_json::from_str::<RunId>("\"../x\"").is_err());
        assert_eq!(
            serde_json::to_string(&Generation(7)).unwrap(),
            "7",
            "generations are plain numbers on the wire"
        );
    }
}
