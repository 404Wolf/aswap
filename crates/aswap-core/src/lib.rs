//! aswap core types and pure policy.
//!
//! Nothing in this crate does I/O: no files, network, processes, environment
//! or clocks. Time is always passed in (`at`, Unix seconds; [`MonoTime`] for
//! deadlines). No provider is named here: facts about a provider live in its
//! [`Manifest`], loaded by `aswap-kinds`. See docs/ASWAPD-DESIGN.md, sections
//! 3 and 4.

pub mod account;
pub mod keeper;
pub mod manifest;
pub mod reset;
pub mod run;
pub mod screen;
pub mod secret;
pub mod select;
pub mod time;
pub mod usage;

pub use account::{Account, AccountId, IdentityHash, KindId};
pub use manifest::Manifest;
pub use run::{KindError, LaunchConstraints, LimitSource, RunEvent, ScreenRead, SessionId};
pub use screen::{Key, Screen};
pub use secret::Secret;
pub use select::Prefer;
pub use time::MonoTime;
pub use usage::{Cached, Health, ReadError, Reason, Usage, Window};
