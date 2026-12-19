//! What an account kind tells about a run and a screen: provider-neutral
//! values the kinds produce (`aswap-kinds`) and the supervisor, aswapd and
//! the wire messages carry. See docs/ASWAPD-DESIGN.md, section 4
//! (`AccountKind`).
use crate::usage::Usage;
use serde::{Deserialize, Serialize};
use std::fmt;

/// A provider session (conversation) id, as the CLI resumes it: ASCII
/// letters, digits, `-` and `_`, at most 128 bytes. Kinds may demand a
/// stricter form (a UUID) in `resume_args`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionId(String);
impl SessionId {
    pub const MAX: usize = 128;
    pub fn new(id: impl Into<String>) -> Result<Self, crate::account::IdError> {
        use crate::account::IdError;
        let id = id.into();
        if id.is_empty() {
            return Err(IdError::Empty);
        }
        if id.len() > Self::MAX {
            return Err(IdError::TooLong);
        }
        if !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(IdError::Character);
        }
        Ok(Self(id))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for SessionId {
    type Error = crate::account::IdError;
    fn try_from(id: String) -> Result<Self, Self::Error> {
        Self::new(id)
    }
}
impl From<SessionId> for String {
    fn from(id: SessionId) -> Self {
        id.0
    }
}
impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a usage screen says, as the kind's usage parser reads it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "usage", rename_all = "kebab-case")]
pub enum ScreenRead {
    /// A complete reading (it passes [`Usage::check`]).
    Usage(Usage),
    /// The usage screen is there but not finished drawing: read again.
    NotYet,
    /// The TUI asks for a login.
    LoginRequired,
    /// No known layout.
    Unrecognized,
}

/// Where a usage-limit observation came from, which decides how aswapd
/// handles it (docs/ASWAPD-DESIGN.md section 8, "Evidence and
/// confirmation"): transcript evidence is trusted as confirmed; screen
/// evidence (under the supervisor's redraw guards) is confirmed only by
/// aswapd's usage showing the window exhausted, else by a poll now, and an
/// unconfirmed one moves only that run and blocks no account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LimitSource {
    /// Screen: the provider's own limit notice.
    Notice,
    /// Screen: a failed automatic compaction blamed on the weekly limit, as
    /// drawn (the same failure recorded in the transcript is
    /// [`LimitSource::Transcript`]).
    Compaction,
    /// Screen: the provider's "what do you want to do" limit menu.
    Menu,
    /// Transcript: a limit entry the provider appended to the session (or a
    /// subagent) transcript since launch, including a weekly-limit
    /// compaction failure.
    Transcript,
}
impl LimitSource {
    /// Whether the evidence counts as a confirmed limit by itself
    /// (transcript), rather than needing aswapd's usage to confirm it
    /// (screen).
    pub fn trusted(self) -> bool {
        match self {
            Self::Transcript => true,
            Self::Notice | Self::Compaction | Self::Menu => false,
        }
    }
}

/// One thing a run's screen or transcript shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum RunEvent {
    /// The account hit a usage limit.
    Limit {
        source: LimitSource,
        /// Tells one notice from another when the provider numbers them
        /// (a hash of the notice's error id, never its text): a redraw of
        /// an already counted notice carries the same id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
    },
    /// The login expired or was revoked.
    LoginExpired,
    /// The provider rejected the model for this account.
    ModelRejected,
    /// The run waits at its prompt (the manifest's idle patterns); the
    /// supervisor adds the quiet time.
    Idle,
    /// Transcript: a new user turn by this run, at `at_ms` (the entry's
    /// time, Unix milliseconds); `failed` when the provider recorded the
    /// turn as failed (it made no progress). See `run.early_notice_s` in
    /// the manifest.
    Turn {
        at_ms: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        failed: bool,
    },
    /// Transcript: the provider made progress (model output, a tool
    /// result) at `at_ms` (the entry's time, Unix milliseconds). See
    /// `run.early_notice_s` in the manifest.
    Progress { at_ms: u64 },
}
impl RunEvent {
    /// A limit from `source` without a notice id.
    pub fn limit(source: LimitSource) -> Self {
        Self::Limit { source, id: None }
    }
}

/// What a launch's arguments ask of the account that runs it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchConstraints {
    /// The model the arguments name, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The model family that model belongs to, when the kind's quota is
    /// kept per family.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
}

/// Why a kind refused something. Fixed codes: never a token, a screen or
/// an argument's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KindError {
    /// The credentials are not the kind's format.
    Credentials,
    /// The arguments carry an option aswap sets itself, or one the kind
    /// refuses.
    RefusedArg,
    /// The arguments cannot be replayed safely (an option of unknown arity).
    AmbiguousArgs,
    /// The session id is not one the CLI can resume.
    Session,
}
impl fmt::Display for KindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Credentials => "credentials-unrecognized",
            Self::RefusedArg => "argument-refused",
            Self::AmbiguousArgs => "arguments-ambiguous",
            Self::Session => "session-id-invalid",
        })
    }
}
impl std::error::Error for KindError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::IdError;

    #[test]
    fn session_ids_are_safe_text() {
        assert!(SessionId::new("0b6f1c3e-1111-4222-8333-944455556666").is_ok());
        assert!(SessionId::new("conv_01").is_ok());
        assert_eq!(SessionId::new(""), Err(IdError::Empty));
        for bad in ["a b", "../x", "a/b", "a.b", "-\n"] {
            assert_eq!(SessionId::new(bad), Err(IdError::Character), "{bad}");
        }
        assert_eq!(SessionId::new("a".repeat(129)), Err(IdError::TooLong));
        assert!(serde_json::from_str::<SessionId>("\"a b\"").is_err());
    }

    #[test]
    fn events_and_reads_have_stable_json() {
        let event = RunEvent::limit(LimitSource::Compaction);
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(json, r#"{"event":"limit","source":"compaction"}"#);
        assert_eq!(serde_json::from_str::<RunEvent>(&json).unwrap(), event);
        let numbered = RunEvent::Limit {
            source: LimitSource::Notice,
            id: Some(42),
        };
        let json = serde_json::to_string(&numbered).unwrap();
        assert_eq!(json, r#"{"event":"limit","source":"notice","id":42}"#);
        assert_eq!(serde_json::from_str::<RunEvent>(&json).unwrap(), numbered);
        assert_eq!(
            serde_json::to_string(&RunEvent::Turn {
                at_ms: 7,
                failed: false
            })
            .unwrap(),
            r#"{"event":"turn","at_ms":7}"#
        );
        let failed = RunEvent::Turn {
            at_ms: 7,
            failed: true,
        };
        let json = serde_json::to_string(&failed).unwrap();
        assert_eq!(json, r#"{"event":"turn","at_ms":7,"failed":true}"#);
        assert_eq!(serde_json::from_str::<RunEvent>(&json).unwrap(), failed);
        assert_eq!(
            serde_json::to_string(&RunEvent::Progress { at_ms: 8 }).unwrap(),
            r#"{"event":"progress","at_ms":8}"#
        );
        assert_eq!(
            serde_json::to_string(&RunEvent::LoginExpired).unwrap(),
            r#"{"event":"login-expired"}"#
        );
        assert_eq!(
            serde_json::to_string(&ScreenRead::NotYet).unwrap(),
            r#"{"outcome":"not-yet"}"#
        );
        let read: ScreenRead =
            serde_json::from_str(r#"{"outcome":"usage","usage":{"windows":[]}}"#).unwrap();
        assert_eq!(read, ScreenRead::Usage(Usage::default()));
        assert_eq!(KindError::RefusedArg.to_string(), "argument-refused");
    }

    #[test]
    fn only_transcript_evidence_is_trusted() {
        assert!(LimitSource::Transcript.trusted());
        for screen in [
            LimitSource::Notice,
            LimitSource::Compaction,
            LimitSource::Menu,
        ] {
            assert!(!screen.trusted(), "{screen:?}");
        }
    }
}
