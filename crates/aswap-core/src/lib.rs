//! aswap core types and pure policy.
//!
//! Nothing in this crate does I/O: no files, network, processes, environment
//! or clocks. Time is always passed in (`at`, Unix seconds; [`MonoTime`] for
//! deadlines). No provider is named here: facts about a provider live in its
//! [`Manifest`], loaded by `aswap-kinds`. See docs/ASWAPD-DESIGN.md, sections
//! 3 and 4.

pub mod account;
pub mod assign;
pub mod gate;
pub mod host;
pub mod keeper;
pub mod manifest;
pub mod reset;
pub mod screen;
pub mod select;
pub mod time;
pub mod usage;

pub use account::{Account, AccountId, IdentityHash, KindId};
pub use host::HostPolicy;
pub use manifest::Manifest;
pub use screen::{Key, Screen};
pub use select::Prefer;
pub use time::MonoTime;
pub use usage::{Cached, Health, ReadError, Reason, Usage, Window};
