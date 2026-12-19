//! Harness kinds and harnesses (spec §4).
//!
//! A [`HarnessKind`] starts a provider and returns a [`Harness`]: a handle
//! that shows its screen, sends it keys, waits for a screen, probes whether
//! it still runs and stops it. Three kinds, named in a manifest's
//! `harness.kind`:
//!
//! - `tui-pty`: a headless PTY for aswapd's usage TUIs. The harness reads
//!   all output itself and answers the TUI's terminal queries.
//! - `interactive-pty`: a PTY between the user's terminal and the provider,
//!   for `aswap run`. Output is mirrored to our stdout as it is read; the
//!   supervisor's event loop polls [`crate::PtyHarness::master`] and
//!   forwards the user's input with [`crate::PtyHarness::write_raw`].
//! - `passthrough`: no PTY, for a one-shot call whose input or output is
//!   not a terminal: plain pipes, output copied byte for byte.
//!
//! Handoff (`adopt`, `freeze`) arrives in P12: until then both return
//! [`PtyError::Unsupported`] (`freeze` first refuses off the forking
//! thread, [`PtyError::NotForkThread`]).
//!
//! The trait methods are exactly spec §4's, plus [`Harness::type_text`]
//! for manifest `type` steps (keys alone cannot carry text).
use crate::{PtyError, Result};
use aswap_core::{Key, MonoTime, Screen};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ffi::OsString, os::fd::OwnedFd, path::PathBuf, time::Duration};

pub use crate::process::Exit;

/// What to start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Start from an empty environment (helpers run isolated); otherwise
    /// ours is inherited.
    pub env_clear: bool,
    /// Variables set on top.
    pub env: Vec<(OsString, OsString)>,
    pub cwd: Option<PathBuf>,
    /// Terminal columns and rows (manifest `harness.size`). An
    /// interactive harness uses the user's terminal size when it has one.
    pub size: [u16; 2],
}
impl LaunchSpec {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env_clear: false,
            env: Vec::new(),
            cwd: None,
            size: [80, 24],
        }
    }
    pub(crate) fn command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(&self.program);
        command.args(&self.args);
        if self.env_clear {
            command.env_clear();
        }
        command.envs(self.env.iter().map(|(k, v)| (k, v)));
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        command
    }
}

/// Whether the provider still runs. Probing never reaps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Liveness {
    Running,
    Exited(Exit),
}

/// Why [`Harness::wait`] returned without the screen it waited for. Each
/// carries the last screen (its `Debug` is redacted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaitErr {
    /// The deadline passed.
    Timeout(Screen),
    /// The provider exited (and its output was read to the end).
    Exited(Screen, Exit),
    /// Reading the provider failed.
    Failed(Screen, PtyError),
}
impl WaitErr {
    pub fn screen(&self) -> &Screen {
        match self {
            Self::Timeout(s) | Self::Exited(s, _) | Self::Failed(s, _) => s,
        }
    }
    /// A fixed code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Timeout(_) => "wait-timeout",
            Self::Exited(..) => "exited",
            Self::Failed(_, e) => e.code(),
        }
    }
}

/// What a harness hands to the next image across an exec (spec §10):
/// filled in by P12. Serializable; the descriptors travel in [`FdMap`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessState {
    pub kind: String,
    pub pid: u32,
    pub pgid: u32,
    pub size: [u16; 2],
}

/// Descriptors passed across an exec, by name (P12).
#[derive(Debug, Default)]
pub struct FdMap {
    pub fds: BTreeMap<String, OwnedFd>,
}

/// A way to run a provider: `tui-pty`, `interactive-pty` or `passthrough`.
pub trait HarnessKind: Send + Sync {
    /// Starts the provider. The calling thread forks it and must outlive
    /// it (see [`crate::process`]).
    fn launch(&self, spec: &LaunchSpec) -> Result<Box<dyn Harness>>;
    /// Takes over a provider after a handoff (P12; unsupported until then).
    fn adopt(&self, state: &HarnessState, fds: &mut FdMap) -> Result<Box<dyn Harness>>;
}

/// A running provider.
pub trait Harness: Send {
    /// The screen as last read.
    fn screen(&self) -> Screen;
    /// Sends keys, in order.
    fn send(&mut self, keys: &[Key]) -> Result<()>;
    /// Types text as it is (not an addition to spec §4's trait: manifest
    /// `type` steps need it).
    fn type_text(&mut self, text: &str) -> Result<()>;
    /// Reads output until `until` holds for the screen (checked first on
    /// the current one), the provider exits, or `deadline` passes
    /// ([`crate::clock`]).
    fn wait(
        &mut self,
        until: &dyn Fn(&Screen) -> bool,
        deadline: MonoTime,
    ) -> Result<Screen, WaitErr>;
    /// Whether the provider still runs; never reaps it.
    fn liveness(&mut self) -> Liveness;
    /// `SIGTERM` to its process group, up to `grace`, then `SIGKILL` to the
    /// group and reap: nothing is left running, no zombie.
    fn stop(self: Box<Self>, grace: Duration);
    /// Handoff: fds + pids, no reads pending (P12; unsupported until then).
    fn freeze(&mut self) -> Result<HarnessState>;
}

/// `tui-pty`.
pub struct TuiPty;
/// `interactive-pty`.
pub struct InteractivePty;
/// `passthrough`.
pub struct PassthroughKind;

impl HarnessKind for TuiPty {
    fn launch(&self, spec: &LaunchSpec) -> Result<Box<dyn Harness>> {
        Ok(Box::new(crate::PtyHarness::headless(spec)?))
    }
    fn adopt(&self, _: &HarnessState, _: &mut FdMap) -> Result<Box<dyn Harness>> {
        Err(PtyError::Unsupported)
    }
}
impl HarnessKind for InteractivePty {
    fn launch(&self, spec: &LaunchSpec) -> Result<Box<dyn Harness>> {
        Ok(Box::new(crate::PtyHarness::interactive(spec)?))
    }
    fn adopt(&self, _: &HarnessState, _: &mut FdMap) -> Result<Box<dyn Harness>> {
        Err(PtyError::Unsupported)
    }
}
impl HarnessKind for PassthroughKind {
    fn launch(&self, spec: &LaunchSpec) -> Result<Box<dyn Harness>> {
        Ok(Box::new(crate::Passthrough::launch(spec)?))
    }
    fn adopt(&self, _: &HarnessState, _: &mut FdMap) -> Result<Box<dyn Harness>> {
        Err(PtyError::Unsupported)
    }
}

/// Every harness kind's name.
pub const KINDS: [&str; 3] = ["tui-pty", "interactive-pty", "passthrough"];

/// The harness kind a manifest names.
pub fn harness_kind(name: &str) -> Result<&'static dyn HarnessKind> {
    match name {
        "tui-pty" => Ok(&TuiPty),
        "interactive-pty" => Ok(&InteractivePty),
        "passthrough" => Ok(&PassthroughKind),
        _ => Err(PtyError::UnknownHarnessKind),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_resolves_and_nothing_else() {
        for name in KINDS {
            assert!(harness_kind(name).is_ok(), "{name}");
        }
        assert_eq!(
            harness_kind("tui").err(),
            Some(PtyError::UnknownHarnessKind)
        );
    }

    #[test]
    fn adopt_is_unsupported_until_handoff() {
        let state = HarnessState {
            kind: "tui-pty".into(),
            pid: 1,
            pgid: 1,
            size: [80, 24],
        };
        for name in KINDS {
            let kind = harness_kind(name).unwrap();
            assert_eq!(
                kind.adopt(&state, &mut FdMap::default()).err(),
                Some(PtyError::Unsupported)
            );
        }
    }
}
