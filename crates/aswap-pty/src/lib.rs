//! aswap's OS layer for provider TUIs (docs/ASWAPD-DESIGN.md, sections 3,
//! 4, 6 and 10): PTYs, process hygiene, vt100 screens, key encoding, the
//! harness kinds and the step driver.
//!
//! Provider-neutral: what to run, which keys to send and what to wait for
//! come from a kind's manifest; nothing here names a provider.
//!
//! - [`process`]: spawn in a new session (own process group) with
//!   `PR_SET_PDEATHSIG` (Linux), a non-reaping exit probe, process-group
//!   kill, reaping on stop and drop (no zombies). The provider is forked
//!   by the thread that keeps it: see [`process::Process::require_fork_thread`].
//! - [`pty`]: PTY pairs and window sizes.
//! - [`term`]: vt100 output to [`aswap_core::Screen`], answering terminal
//!   queries for a headless TUI.
//! - [`keys`]: [`aswap_core::Key`] to terminal bytes.
//! - [`harness`]: the [`HarnessKind`] and [`Harness`] traits (spec §4) and
//!   the kinds `tui-pty`, `interactive-pty` and `passthrough`.
//! - [`driver`]: manifest steps, dialogs, ready / login-required
//!   detection and dismiss keys over any [`Harness`].
//!
//! Screens may hold account details: no type here prints one, and errors
//! are fixed codes.

pub mod clock;
pub mod driver;
mod error;
pub mod harness;
pub mod keys;
mod passthrough;
pub mod process;
pub mod pty;
pub mod term;
mod tui;

pub use error::{PtyError, Result};
pub use harness::{
    Exit, FdMap, Harness, HarnessKind, HarnessState, LaunchSpec, Liveness, WaitErr, harness_kind,
};
pub use passthrough::Passthrough;
pub use tui::PtyHarness;
