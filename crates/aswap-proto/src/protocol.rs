//! Protocol numbers and the version handshake.
//!
//! Every surface that carries aswap messages between processes has its own
//! protocol number, and both ends must have exactly the same one (spec
//! rule 6: hub and clients deploy from one flake and hand off together, so
//! there is no compatibility window to keep). The surfaces are:
//!
//! | surface | number | messages |
//! |---|---|---|
//! | local socket | [`LOCAL_PROTOCOL`] | [`crate::local`] |
//! | hub link | [`HUB_PROTOCOL`] | [`crate::hub`] |
//! | handoff state | `HANDOFF_PROTOCOL` (added with the handoff, P12) | `HandoffState` |
//!
//! A surface's number changes whenever the shape of any of its messages
//! changes; the schema-fingerprint test (`tests/fingerprint.rs`) fails until
//! it does, because the golden of a released number is never rewritten.
//!
//! The handshake itself ([`crate::local::Hello`], [`crate::hub::Hello`] and
//! their greetings) is frozen: it must decode across every protocol number,
//! so that a peer on another number is told so instead of being dropped.
use serde::{Deserialize, Serialize};
use std::fmt;

/// A protocol number of one surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Protocol(pub u32);
impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The local socket (agent ⇄ supervisors and CLI commands).
pub const LOCAL_PROTOCOL: Protocol = Protocol(1);
/// The hub link (agent ⇄ aswapd).
pub const HUB_PROTOCOL: Protocol = Protocol(1);

/// The answer to a `Hello` whose protocol is not exactly ours: names ours,
/// then the connection closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionMismatch {
    pub protocol: Protocol,
}

/// Exact match: `Ok` when `theirs` is `ours`, else the mismatch to send.
pub fn check(ours: Protocol, theirs: Protocol) -> Result<(), VersionMismatch> {
    if ours == theirs {
        Ok(())
    } else {
        Err(VersionMismatch { protocol: ours })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_is_exact() {
        assert!(check(Protocol(3), Protocol(3)).is_ok());
        assert_eq!(
            check(Protocol(3), Protocol(2)),
            Err(VersionMismatch {
                protocol: Protocol(3)
            })
        );
        assert!(check(Protocol(3), Protocol(4)).is_err());
    }
}
