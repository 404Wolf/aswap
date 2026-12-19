//! Scenario files for the `fake-tui` binary.
//!
//! A scenario is a TOML state machine. Each state may draw a screen, run
//! side effects on entry, move on input or on a timer, stream numbered
//! output, or wedge (stop reading and writing). Example:
//!
//! ```toml
//! name = "minimal"
//! start = "boot"
//! start_delay_ms = 0        # slow start: sleep before the first byte
//!
//! [stream]                  # numbered output, used by states with stream = true
//! interval_ms = 5
//!
//! [states.boot]
//! screen = "Synthetic TUI\n> "
//! after = { ms = 100, goto = "idle" }
//!
//! [states.idle]
//! screen = "> "
//! on = [{ input = "/stats\r", goto = "stats" }]
//!
//! [states.stats]
//! screen = "window 42% used"
//! effects = [{ kind = "write", path = "creds.json", contents = "{gen}" }]
//! ```
//!
//! Effect paths are relative to the fake's base directory (see
//! [`Scenario::home_env`]); absolute paths and `..` are rejected so a
//! scenario cannot write outside its temporary home.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Component, Path};

/// A parsed, validated scenario.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    /// Free-form name, for error messages.
    pub name: String,
    /// The first state.
    pub start: String,
    /// Sleep this long before entering `start` (a slow-starting TUI).
    #[serde(default)]
    pub start_delay_ms: u64,
    /// Switch to the alternate screen at start and back at exit.
    #[serde(default)]
    pub alt_screen: bool,
    /// Put the terminal in raw mode while running (default true), restoring
    /// it on every exit path the fake controls.
    #[serde(default = "default_true")]
    pub raw_mode: bool,
    /// Ignore SIGTERM (a TUI that only dies to SIGKILL).
    #[serde(default)]
    pub ignore_sigterm: bool,
    /// Printed, followed by a newline, when the first argument is
    /// `--version`; the fake then exits 0.
    #[serde(default)]
    pub version: Option<String>,
    /// Name of the environment variable holding the base directory for
    /// effect paths (for example the kind's config directory variable in
    /// test data). Unset: `FAKE_TUI_HOME`, then `HOME`.
    #[serde(default)]
    pub home_env: Option<String>,
    /// Numbered output stream settings.
    #[serde(default)]
    pub stream: Option<StreamConfig>,
    /// The states, by name.
    pub states: BTreeMap<String, State>,
}

fn default_true() -> bool {
    true
}

/// Numbered output: one line `<prefix><seq:08>\r\n` per tick, `seq`
/// counting from 1 across the whole process (see [`crate::stream`]).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StreamConfig {
    /// Milliseconds between lines.
    pub interval_ms: u64,
    /// Line prefix; default [`crate::stream::DEFAULT_PREFIX`].
    #[serde(default = "default_prefix")]
    pub prefix: String,
}

fn default_prefix() -> String {
    crate::stream::DEFAULT_PREFIX.to_owned()
}

/// One state of the machine.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// Screen drawn on entry: the terminal is cleared, then the text is
    /// written with `\n` turned into `\r\n`.
    #[serde(default)]
    pub screen: Option<String>,
    /// Effects run on entry, after the screen is drawn.
    #[serde(default)]
    pub effects: Vec<Effect>,
    /// Input transitions, matched against the pending input; the match that
    /// ends first wins, ties go to the earlier transition. Pending input is
    /// input not yet consumed by a match, including type-ahead from earlier
    /// states (see `fake_tui` docs: a timer leaving a state with input
    /// transitions discards it). Matching runs on every read and right after
    /// entry.
    #[serde(default)]
    pub on: Vec<Transition>,
    /// Timer transition, armed on entry.
    #[serde(default)]
    pub after: Option<Timer>,
    /// Emit the numbered stream while in this state.
    #[serde(default)]
    pub stream: bool,
    /// After entry (screen, effects), stop reading input, writing output
    /// and running timers. Only signals end the process.
    #[serde(default)]
    pub wedge: bool,
}

/// Move when the pending input contains `input`. Bytes up to the end of the
/// match are consumed; later bytes stay pending (type-ahead) and are matched
/// in the target state.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    /// Bytes to wait for (TOML escapes such as `\r` and `\u001b` work).
    pub input: String,
    /// Effects run when the input matches, before moving.
    #[serde(default)]
    pub effects: Vec<Effect>,
    /// Target state; none stays in the current state (the matched input is
    /// consumed, the screen is not redrawn).
    #[serde(default)]
    pub goto: Option<String>,
}

/// Move after `ms` milliseconds in the state.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Timer {
    /// Delay from state entry.
    pub ms: u64,
    /// Effects run when the timer fires, before moving.
    #[serde(default)]
    pub effects: Vec<Effect>,
    /// Target state; none re-enters nothing and only runs the effects.
    #[serde(default)]
    pub goto: Option<String>,
}

/// A side effect. Text fields expand `{gen}` (a counter bumped by every
/// `write`, starting at 1) and `{pid}`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Effect {
    /// Atomically replace a file (mode 0600): credential rotation.
    Write { path: String, contents: String },
    /// Append to a file (mode 0600): transcript entries.
    Append { path: String, contents: String },
    /// Delete a file if present: logout.
    Remove { path: String },
    /// Write raw text to the terminal (no clear, `\n` becomes `\r\n`).
    Output { text: String },
    /// Exit with this status.
    Exit { code: i32 },
}

impl Effect {
    fn path(&self) -> Option<&str> {
        match self {
            Effect::Write { path, .. } | Effect::Append { path, .. } | Effect::Remove { path } => {
                Some(path)
            }
            Effect::Output { .. } | Effect::Exit { .. } => None,
        }
    }
}

/// Why a scenario was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioError(pub String);

impl std::fmt::Display for ScenarioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScenarioError {}

impl Scenario {
    /// Parse and validate TOML text.
    pub fn parse(text: &str) -> Result<Self, ScenarioError> {
        let scenario: Scenario =
            toml::from_str(text).map_err(|error| ScenarioError(format!("parse: {error}")))?;
        scenario.validate()?;
        Ok(scenario)
    }

    /// Read, parse and validate a scenario file.
    pub fn load(path: &Path) -> Result<Self, ScenarioError> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| ScenarioError(format!("read {}: {error}", path.display())))?;
        Self::parse(&text)
    }

    /// Check references, paths and settings.
    pub fn validate(&self) -> Result<(), ScenarioError> {
        let fail = |message: String| Err(ScenarioError(format!("{}: {message}", self.name)));
        if !self.states.contains_key(&self.start) {
            return fail(format!("start state `{}` is not defined", self.start));
        }
        if let Some(stream) = &self.stream {
            if stream.interval_ms == 0 {
                return fail("stream.interval_ms must be positive".into());
            }
            if stream.prefix.is_empty() {
                return fail("stream.prefix must not be empty".into());
            }
        }
        for (name, state) in &self.states {
            let targets = state
                .on
                .iter()
                .filter_map(|t| t.goto.as_ref())
                .chain(state.after.iter().filter_map(|t| t.goto.as_ref()));
            for target in targets {
                if !self.states.contains_key(target) {
                    return fail(format!("state `{name}` goes to undefined state `{target}`"));
                }
            }
            if state.on.iter().any(|t| t.input.is_empty()) {
                return fail(format!("state `{name}` has a transition with empty input"));
            }
            if state.stream && self.stream.is_none() {
                return fail(format!("state `{name}` streams but [stream] is not set"));
            }
            if state.wedge && (!state.on.is_empty() || state.after.is_some()) {
                return fail(format!("wedged state `{name}` cannot have transitions"));
            }
            let effects = state
                .effects
                .iter()
                .chain(state.on.iter().flat_map(|t| &t.effects))
                .chain(state.after.iter().flat_map(|t| &t.effects));
            for effect in effects {
                if let Some(path) = effect.path()
                    && !is_contained(path)
                {
                    return fail(format!(
                        "state `{name}`: effect path `{path}` must be relative without `..`"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Relative, non-empty and without `..`, so it stays under the base dir.
fn is_contained(path: &str) -> bool {
    let path = Path::new(path);
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containment() {
        assert!(is_contained("a/b.json"));
        assert!(is_contained("./a"));
        assert!(!is_contained("/etc/x"));
        assert!(!is_contained("a/../../x"));
        assert!(!is_contained(""));
    }
}
