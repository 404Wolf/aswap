//! aswap's wire protocol (spec sections 7 and 8; docs/ASWAPD-DESIGN.md).
//!
//! - [`codec`]: frames, a `u32` big-endian length (at most 1 MiB) and one
//!   JSON value of a typed enum.
//! - [`protocol`]: protocol numbers per surface, exact match.
//! - [`local`] and [`hub`]: every message on the local socket and on the
//!   hub link; [`types`]: their shared payloads; [`ids`]: run, session and
//!   host ids.
//! - [`socket`]: the agent-owned local Unix socket (server and clients,
//!   peer-uid checks). The hub link's transport is TCP + Noise (P7b).
//!
//! Nothing here logs or prints: errors are fixed codes, never a peer's
//! bytes, and credentials in transit never show in `Debug`.
// Messages are short-lived values moved once into a frame or out of one;
// boxing their larger payloads would only add allocations.
#![allow(clippy::large_enum_variant)]

pub mod clock;
pub mod codec;
pub mod hub;
pub mod ids;
pub mod local;
pub mod protocol;
pub mod socket;
pub mod types;

pub use codec::{FrameError, MAX_FRAME};
pub use ids::{Generation, HostName, RequestId, RunId, SessionId};
pub use protocol::{HUB_PROTOCOL, LOCAL_PROTOCOL, Protocol, VersionMismatch};
