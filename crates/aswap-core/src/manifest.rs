//! The account kind manifest: every fact about a provider that the code
//! does not need to know, one TOML file per kind (docs/ASWAPD-DESIGN.md,
//! section 4). Behaviour that needs code is named here (`access_only`,
//! `parser`, `limit_screen`) and implemented behind the kind's trait.
//!
//! [`Manifest::parse`] reads and validates one: unknown fields are refused,
//! every pattern must compile, and numbers must be sane.
use crate::{account::KindId, screen::Key};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt};

mod validate;

/// A regular expression from a manifest, compiled when it is read.
#[derive(Clone)]
pub struct Pattern(regex::Regex);
impl Pattern {
    /// Compiled patterns are bounded so a manifest cannot ask for a huge
    /// automaton.
    const SIZE_LIMIT: usize = 1 << 20;
    pub fn new(source: &str) -> Result<Self, regex::Error> {
        regex::RegexBuilder::new(source)
            .size_limit(Self::SIZE_LIMIT)
            .build()
            .map(Self)
    }
    pub fn regex(&self) -> &regex::Regex {
        &self.0
    }
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}
impl PartialEq for Pattern {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}
impl fmt::Debug for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pattern({:?})", self.as_str())
    }
}
impl Serialize for Pattern {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}
impl<'de> Deserialize<'de> for Pattern {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let source = String::deserialize(d)?;
        Self::new(&source).map_err(|_| {
            serde::de::Error::custom(format_args!("pattern {source:?} does not compile"))
        })
    }
}

/// One kind's manifest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub kind: Kind,
    pub home: Home,
    pub credentials: Credentials,
    pub harness: Harness,
    pub usage: UsageSteps,
    pub run: Run,
    #[serde(default)]
    pub actions: Actions,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kind {
    pub id: KindId,
    /// The provider CLI's executable name, looked up on PATH.
    pub binary: String,
    /// The environment variable that names the real binary instead (for
    /// PATH wrappers).
    pub binary_env: String,
    /// The provider versions this manifest is validated against, e.g.
    /// `>=2.1.81` or `>=1.2, <2`.
    pub versions: String,
    /// Environment variables removed before every launch of this kind's
    /// CLI, the hub's harness and client runs alike: a money and identity
    /// guard, so no inherited variable can switch the CLI to paid credits,
    /// another account or another backend. Applied before the harness's
    /// own `env`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_remove: Vec<String>,
}

/// How a provider finds its home directory, and what in it is private.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Home {
    /// The environment variable that points the CLI at its home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// Or a command-line flag, with `{home}` where the path goes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag: Option<String>,
    /// Credential files, relative to the home: harvested on the hub, never
    /// shared between views.
    pub credentials: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_config: Option<AccountConfig>,
    /// What of the rest of the home is shared between accounts' views.
    pub shared: Shared,
    /// Files written into a fresh home before the CLI first runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seed: Vec<Seed>,
}

/// A config file holding both shared settings and account-private keys.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    pub file: String,
    #[serde(default)]
    pub private_keys: Vec<String>,
    #[serde(default)]
    pub private_prefixes: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Shared {
    /// Everything but the credentials and private config is shared.
    Rest,
    /// Nothing is shared.
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seed {
    pub file: String,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    /// The named `access_only` transform in the kind's code.
    pub access_only: String,
    pub expiry: Expiry,
    /// JSON pointers into the credentials (or account config) whose values
    /// together identify the login.
    pub identity: Vec<String>,
    /// The CLI refreshes its own login inside this many seconds of expiry.
    pub refresh_lead_s: u64,
}

/// Where the access token's expiry is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expiry {
    /// A JSON pointer into the credentials file.
    pub pointer: String,
    pub unit: ExpiryUnit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExpiryUnit {
    /// Unix milliseconds.
    Ms,
    /// Unix seconds.
    S,
    /// The pointer names a JWT; its `exp` claim (Unix seconds) is the expiry.
    JwtExp,
    /// An RFC 3339 timestamp string.
    Rfc3339,
}

/// How the provider TUI is run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Harness {
    /// The harness kind (`tui-pty`, `interactive-pty`, `passthrough`).
    pub kind: String,
    /// Extra environment; values may use `{home}`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Columns and rows.
    pub size: [u16; 2],
    pub lifecycle: Lifecycle,
    /// Restart a persistent TUI after this many seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recycle_after_s: Option<u64>,
    pub ready: Ready,
    /// Any of these on screen means the account needs a login.
    pub login_required: Vec<Pattern>,
    #[serde(default)]
    pub dialogs: Vec<Dialog>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Lifecycle {
    /// One TUI per identity, kept running and recycled.
    Persistent,
    /// A TUI started for each poll and stopped after it.
    PerPoll,
}

/// When the TUI is ready for input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ready {
    pub any: Vec<Pattern>,
    pub timeout_s: u64,
}

/// A dialog the harness answers by itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dialog {
    #[serde(rename = "match")]
    pub matches: Pattern,
    pub keys: Vec<Key>,
}

/// One step of a scripted interaction.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawStep", into = "RawStep")]
pub enum Step {
    /// Type this text.
    Type(String),
    /// Press this key.
    Key(Key),
    /// Wait until the screen matches, at most `timeout_s` seconds.
    Wait { until: Pattern, timeout_s: u64 },
}
/// A step as TOML writes it: exactly one of `type`, `key` or `wait`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<Key>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wait: Option<Pattern>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_s: Option<u64>,
}
impl TryFrom<RawStep> for Step {
    type Error = &'static str;
    fn try_from(raw: RawStep) -> Result<Self, Self::Error> {
        match raw {
            RawStep {
                text: Some(text),
                key: None,
                wait: None,
                timeout_s: None,
            } => Ok(Step::Type(text)),
            RawStep {
                text: None,
                key: Some(key),
                wait: None,
                timeout_s: None,
            } => Ok(Step::Key(key)),
            RawStep {
                text: None,
                key: None,
                wait: Some(until),
                timeout_s: Some(timeout_s),
            } => Ok(Step::Wait { until, timeout_s }),
            RawStep {
                wait: Some(_),
                timeout_s: None,
                ..
            } => Err("a wait step needs timeout_s"),
            _ => Err("a step is exactly one of type, key or wait"),
        }
    }
}
impl From<Step> for RawStep {
    fn from(step: Step) -> Self {
        match step {
            Step::Type(text) => RawStep {
                text: Some(text),
                ..Default::default()
            },
            Step::Key(key) => RawStep {
                key: Some(key),
                ..Default::default()
            },
            Step::Wait { until, timeout_s } => RawStep {
                wait: Some(until),
                timeout_s: Some(timeout_s),
                ..Default::default()
            },
        }
    }
}

/// How usage is read from the TUI.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSteps {
    pub steps: Vec<Step>,
    /// Keys that close the usage screen afterwards.
    #[serde(default)]
    pub dismiss: Vec<Key>,
    /// The named screen parser in the kind's code.
    pub parser: String,
    /// Seconds between polls.
    pub interval_s: u64,
    /// The least seconds between two reads of one login, forced reads included.
    pub floor_s: u64,
}

/// How a run of the provider is launched and watched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    /// Arguments that start a new session with a chosen id (`{session}`);
    /// empty when the CLI cannot be given one.
    #[serde(default)]
    pub new_session: Vec<String>,
    /// Arguments that resume session `{session}`.
    pub resume: Vec<String>,
    /// The named limit-screen classifier in the kind's code.
    pub limit_screen: String,
    /// When a run is idle: a safe point to switch.
    pub idle: Idle,
    /// Where session transcripts are, relative to the home (`{session}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcripts: Option<String>,
    /// Fleet-gate spacing between this kind's switches; 0 is unspaced.
    #[serde(default = "default_switch_interval")]
    pub switch_interval_s: u64,
    /// Arguments a run may not pass (aswap sets them itself).
    #[serde(default)]
    pub refuse_args: Vec<String>,
    /// The early-notice rule, for a kind whose resumed conversation redraws
    /// its old limit notices: a screen limit notice within this many
    /// seconds of launch (or resume) may be such a redraw. It counts at once
    /// if this run already made a new turn since launch
    /// ([`crate::RunEvent::Turn`], failed or not); otherwise it is held,
    /// and at launch + this many seconds it counts only if nothing after
    /// the notice cleared it. A held notice is cleared by
    /// [`crate::RunEvent::Progress`], or by a `Turn` that is not failed,
    /// after it. The provider exiting while a held notice is pending counts
    /// it. None: a
    /// notice is judged by the other evidence rules alone. 1 to 300.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub early_notice_s: Option<u64>,
}
fn default_switch_interval() -> u64 {
    5
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Idle {
    pub any: Vec<Pattern>,
    /// Seconds without output, with a pattern on screen.
    pub quiet_s: u64,
}

/// Optional TUI actions aswapd may run (each off by default in settings).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Actions {
    /// Redeem a usage-limit reset credit (see `reset`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redeem_reset: Option<Action>,
    /// Start an unstarted weekly window (see `keeper`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keeper: Option<Action>,
}

/// One scripted TUI action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub steps: Vec<Step>,
    #[serde(default)]
    pub dismiss: Vec<Key>,
    /// The named parser for the action's screen, if it reads one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parser: Option<String>,
    /// The usage window the action is about (the keeper's window).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
}

/// Why a manifest was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestError {
    /// Not valid TOML, an unknown or missing field, or a pattern that does
    /// not compile.
    Parse(String),
    /// A field's value is not allowed.
    Invalid {
        field: String,
        problem: &'static str,
    },
}
impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(message) => write!(f, "manifest: {message}"),
            Self::Invalid { field, problem } => write!(f, "manifest: {field}: {problem}"),
        }
    }
}
impl std::error::Error for ManifestError {}

impl Manifest {
    /// Reads and validates a manifest.
    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        let manifest: Self =
            toml::from_str(text).map_err(|e| ManifestError::Parse(e.message().to_owned()))?;
        manifest.validate()?;
        Ok(manifest)
    }
    /// Checks everything the types alone do not.
    pub fn validate(&self) -> Result<(), ManifestError> {
        validate::manifest(self)
    }
}

#[cfg(test)]
mod tests;
