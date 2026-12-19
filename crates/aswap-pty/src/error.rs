//! Errors as fixed codes: never a screen, an argument or provider output.
use std::fmt;

/// Why a harness operation failed. [`PtyError::code`] is the fixed code
/// to log or report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PtyError {
    /// No PTY pair could be opened.
    PtyOpen,
    /// The provider could not be started.
    Spawn,
    /// Reading or writing the provider's terminal or pipes failed.
    Io,
    /// The provider stopped reading input for too long.
    InputBlocked,
    /// The provider has exited.
    Exited,
    /// Called off the thread that forked the provider (see
    /// [`crate::process::Process::require_fork_thread`]).
    NotForkThread,
    /// Not implemented by this harness yet (handoff: P12).
    Unsupported,
    /// No harness kind has this name.
    UnknownHarnessKind,
}
impl PtyError {
    pub fn code(self) -> &'static str {
        match self {
            Self::PtyOpen => "pty-open",
            Self::Spawn => "spawn-failed",
            Self::Io => "pty-io",
            Self::InputBlocked => "input-blocked",
            Self::Exited => "exited",
            Self::NotForkThread => "not-fork-thread",
            Self::Unsupported => "unsupported",
            Self::UnknownHarnessKind => "unknown-harness-kind",
        }
    }
}
impl fmt::Display for PtyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for PtyError {}

pub type Result<T, E = PtyError> = std::result::Result<T, E>;
