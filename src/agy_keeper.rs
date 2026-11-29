//! The opt-in agy weekly-window keeper.
//!
//! An agy account's Gemini weekly window starts on its first request after
//! the previous window ended, and then runs a fixed seven days: `/usage`
//! reports an unstarted window with no reset time (or the Unix epoch), and a
//! request made while a window runs doesn't move its reset. So an account
//! nobody used this week has no countdown at all. The keeper, once a day on
//! one designated host, sends one minimal Flash prompt to each such account,
//! and to no other: only when its `gemini-weekly` window has no reset ahead.
//!
//! Off by default, and nothing else in aswap sends model prompts: status,
//! selection and the monitor only read quota with the zero-turn `/usage`.
//! At most one attempt per account (identity, so aliases count once) per UTC
//! day, recorded before the prompt is sent, so a crash or a failure is not
//! retried until the next day. One keeper runs at a time (a lock), accounts
//! go one after another, and a prompt runs in a throwaway root with paid
//! credits off, never in a session's runtime.
//!
//! [`step`] is the whole rule, run against a [`Port`] that tests fake;
//! [`tick`] wires it to the store and the real agy.
use crate::{
    Error, Result, Safe,
    provider::Provider,
    store::{self, Account, Auto, KeepWeekly, Store},
    usage::{Cached, Usage},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{Read, Seek},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// The default model: a small Gemini Flash model, in the Gemini group.
pub const MODEL: &str = "gemini-3.8-flash-low";
/// The prompt: as small as a real turn gets.
pub const PROMPT: &str = "hi";
/// The quota bucket whose window the keeper starts.
pub const WEEKLY: &str = "gemini-weekly";
/// Pause between two prompts of one run.
pub const SPACING: Duration = Duration::from_secs(30);
/// agy's own limit for the turn; it retries rate limits internally.
const PRINT_TIMEOUT: &str = "60s";
/// The keeper's own wall-clock limit for the prompt process.
const SEND_DEADLINE: Duration = Duration::from_secs(90);
/// An access token must stay valid at least this long to be used.
pub const ACCESS_MARGIN: u64 = 600;
/// Output kept per stream, in bytes (only its length is recorded).
const MAX_OUTPUT: u64 = 256 * 1024;
/// Records kept in the keeper's history.
pub const HISTORY: usize = 100;

/// Whether `model` is a plain Gemini Flash chat model: never Pro, never a
/// third-party model, never an image, speech or preview variant.
pub fn valid_model(model: &str) -> bool {
    todo!("agy keeper: not yet")
}

/// What the keeper may do; from the provider's auto settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub mode: KeepWeekly,
    pub host: Option<String>,
    pub model: String,
}
impl Settings {
    pub fn from_auto(auto: &Auto) -> Self {
        Self {
            mode: auto.keep_weekly,
            host: auto.keep_weekly_host.clone(),
            model: auto
                .keep_weekly_model
                .clone()
                .unwrap_or_else(|| MODEL.to_owned()),
        }
    }
}

/// Whether a login can be used now without renewing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// A personal login whose access token outlives [`ACCESS_MARGIN`].
    Live,
    /// The access token aged out (or nearly) and a refresh token remains.
    Stale,
    /// No usable personal login.
    Missing,
}

/// One account as the keeper sees it.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub label: String,
    /// The identity key (aliases share it); none when the login names no
    /// account, and such an account is never sent to.
    pub key: Option<String>,
    /// Live sessions on this profile.
    pub sessions: usize,
    pub access: Access,
    /// The stored usage reading, as it is (not fetched).
    pub cache: Cached,
}

/// Whether the weekly Gemini window runs: none when the reading has no
/// such window. A missing, epoch or passed reset means it hasn't started.
pub fn weekly_active(usage: &Usage, at: u64) -> Option<bool> {
    todo!("agy keeper: not yet")
}
fn weekly_reset(usage: &Usage) -> Option<u64> {
    usage
        .windows
        .iter()
        .find(|w| w.name == WEEKLY)
        .and_then(|w| w.resets_at)
        .filter(|reset| *reset > 0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// The weekly window runs; nothing to do.
    WindowActive,
    /// Dry-run: no window, and `on` would have sent.
    WouldSend,
    /// Recorded just before the prompt; replaced by its result.
    Pending,
    /// The prompt finished successfully.
    Sent,
    /// agy exited with a failure.
    SendFailed,
    /// The prompt hit the keeper's deadline and was killed.
    Timeout,
    /// agy could not be started, or the root not prepared.
    StartFailed,
    /// agy's output mentioned money; the keeper halts.
    Refused,
    /// The access token aged out and could not be renewed.
    AccessStale,
    /// No usable personal login.
    AuthUnavailable,
    /// The quota read before sending failed.
    ProbeFailed,
    /// The quota reading has no Gemini weekly window.
    NoGeminiWindow,
    /// A session runs on the account (so its window runs too).
    InUse,
    /// The account's usage reads are backing off.
    Backoff,
    /// The account is held by a usage limit.
    Limited,
}
impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WindowActive => "window-active",
            Self::WouldSend => "would-send",
            Self::Pending => "pending",
            Self::Sent => "sent",
            Self::SendFailed => "send-failed",
            Self::Timeout => "timeout",
            Self::StartFailed => "start-failed",
            Self::Refused => "refused",
            Self::AccessStale => "access-stale",
            Self::AuthUnavailable => "auth-unavailable",
            Self::ProbeFailed => "probe-failed",
            Self::NoGeminiWindow => "no-gemini-window",
            Self::InUse => "in-use",
            Self::Backoff => "backoff",
            Self::Limited => "limited",
        }
    }
}

/// One check of one account.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub at: u64,
    pub label: String,
    pub outcome: Option<Outcome>,
    /// Set when a prompt was (or would be) sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_before: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_after: Option<u64>,
}

/// One identity's state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    /// The UTC day (YYYY-MM-DD) of the last check; one check per day.
    pub day: Option<String>,
    pub last: Option<Record>,
}

/// `agy-keeper.json`: per-identity day markers and results, plus history.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ledger {
    pub accounts: BTreeMap<String, Entry>,
    /// Set when agy's output mentioned money; cleared by `keep-weekly off`.
    pub halted: Option<String>,
    pub history: Vec<Record>,
}
impl Ledger {
    fn record(&mut self, key: &str, record: Record) {
        let entry = self.accounts.entry(key.to_owned()).or_default();
        entry.last = Some(record.clone());
        if record.outcome != Some(Outcome::Pending) {
            self.history.push(record);
            let excess = self.history.len().saturating_sub(HISTORY);
            self.history.drain(..excess);
        }
    }
    /// The last result recorded for any of these identity keys.
    pub fn last_for(&self, key: &str) -> Option<&Entry> {
        self.accounts.get(key)
    }
}

/// The result of running one prompt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sent {
    /// False when agy (or its root) could not be started.
    pub started: bool,
    pub timed_out: bool,
    pub exit_status: Option<i32>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    /// A failed run's output mentioned money, credits or billing.
    pub money: bool,
}

/// The I/O a keeper run needs.
pub trait Port {
    /// Renews a stale login so it can be used; false when it can't be.
    fn renew(&mut self, label: &str) -> bool;
    /// Reads the account's quota now with the zero-turn `/usage`.
    fn probe(&mut self, label: &str) -> std::result::Result<Usage, String>;
    /// Sends the one prompt.
    fn send(&mut self, label: &str, model: &str) -> Sent;
    fn save(&mut self, ledger: &Ledger) -> Result<()>;
    fn pause(&mut self, duration: Duration);
}

/// What one run did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "run", rename_all = "kebab-case")]
pub enum Run {
    Off,
    /// This host isn't the designated one (or none is designated).
    NotDesignated {
        host: String,
    },
    /// Another keeper holds the lock.
    Busy,
    Halted {
        reason: String,
    },
    Checked {
        mode: String,
        results: Vec<Report>,
    },
}

/// One account's result in a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub label: String,
    /// Checked already today, or an alias of an account checked in this run.
    pub skipped: Option<String>,
    pub outcome: Option<Outcome>,
}
impl Run {
    /// Short text for the terminal.
    pub fn text(&self) -> String {
        match self {
            Self::Off => "agy keep-weekly is off".into(),
            Self::NotDesignated { host } => {
                format!(
                    "agy keep-weekly: this host ({host}) is not the designated one; nothing sent"
                )
            }
            Self::Busy => "agy keep-weekly: another keeper is running".into(),
            Self::Halted { reason } => format!(
                "agy keep-weekly halted ({reason}); `aswap auto agy keep-weekly off` clears it"
            ),
            Self::Checked { mode, results } => {
                let mut lines = vec![format!("agy keep-weekly {mode}")];
                for r in results {
                    let what = r
                        .outcome
                        .map(|o| o.as_str().to_owned())
                        .or_else(|| r.skipped.clone())
                        .unwrap_or_default();
                    lines.push(format!("  {}: {what}", r.label));
                }
                lines.join("\n")
            }
        }
    }
}

/// The UTC day of `at`.
pub fn day(at: u64) -> String {
    chrono::DateTime::from_timestamp(i64::try_from(at).unwrap_or(i64::MAX), 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}
/// When the next day's check may run.
pub fn next_day(at: u64) -> u64 {
    (at / 86_400 + 1) * 86_400
}

/// One keeper run over every agy account.
pub fn step(
    port: &mut impl Port,
    settings: &Settings,
    hostname: &str,
    candidates: Vec<Candidate>,
    ledger: &mut Ledger,
    at: u64,
) -> Result<Run> {
    todo!("agy keeper: not yet")
}
fn finish(
    port: &mut impl Port,
    ledger: &mut Ledger,
    key: &str,
    record: Record,
    results: &mut Vec<Report>,
) -> Result<()> {
    results.push(Report {
        label: record.label.clone(),
        skipped: None,
        outcome: record.outcome,
    });
    ledger.record(key, record);
    port.save(ledger)
}

pub fn ledger_path(store: &Store) -> PathBuf {
    store.root.join("agy-keeper.json")
}
/// Caller holds the store lock.
pub fn load(store: &Store) -> Result<Ledger> {
    let path = ledger_path(store);
    store::no_links(&path)?;
    if path.exists() {
        store::json_read(&path)
    } else {
        Ok(Ledger::default())
    }
}
/// Sets the mode. `off` also clears a halt. Caller holds the store lock.
pub fn set_mode(
    store: &Store,
    provider: Provider,
    settings: &mut Auto,
    mode: KeepWeekly,
) -> Result<()> {
    todo!("agy keeper: not yet")
}

/// The keeper's state for `status --json`: settings, halt and the last
/// result per account label.
pub fn summary(store: &Store, auto: &Auto, accounts: &[Account], at: u64) -> serde_json::Value {
    todo!("agy keeper: not yet")
}
/// Terminal lines for `status`: nothing while the keeper is off and has
/// never run.
pub fn status_lines(summary: &serde_json::Value, at: u64) -> Vec<String> {
    todo!("agy keeper: not yet")
}

/// This machine's host name.
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_owned())
        .unwrap_or_default()
}

fn identity_key(store: &Store, account: &Account) -> Option<String> {
    let profile = store.profile(account.provider, &account.label).ok()?;
    crate::identity::read(account.provider, &profile)
        .ok()?
        .lock_key()
}

/// One keeper run: the designated host only, one at a time.
pub fn tick(store: &Store) -> Result<Run> {
    todo!("agy keeper: not yet")
}

/// Caller holds the store lock.
fn candidate(store: &Store, account: &Account, at: u64) -> Result<Candidate> {
    let profile = store.profile(account.provider, &account.label)?;
    let cache_path = profile.join("usage-cache.json");
    let cache = if cache_path.exists() {
        store::json_read(&cache_path).unwrap_or_default()
    } else {
        Cached::default()
    };
    let login: Option<serde_json::Value> =
        store::json_read(&profile.join(crate::agy::AUTH_FILE)).ok();
    let access = match login {
        Some(login) if crate::agy::auth_valid(&login) => {
            let live = crate::agy::expires_at(&login)
                .is_some_and(|expiry| expiry > at.saturating_add(ACCESS_MARGIN))
                && login
                    .pointer("/token/access_token")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|t| !t.is_empty());
            if live { Access::Live } else { Access::Stale }
        }
        _ => Access::Missing,
    };
    Ok(Candidate {
        label: account.label.clone(),
        key: identity_key(store, account),
        sessions: crate::live::count(store, account)?,
        access,
        cache,
    })
}

fn exclusive(store: &Store) -> Result<Option<std::fs::File>> {
    todo!("agy keeper: not yet")
}

struct StorePort<'a> {
    store: &'a Store,
    accounts: Vec<Account>,
}
impl StorePort<'_> {
    fn account(&self, label: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.label == label)
    }
}
impl Port for StorePort<'_> {
    fn renew(&mut self, _label: &str) -> bool {
        // aswap doesn't renew agy logins yet; the native renewal will be
        // wired here. Until then a stale account is skipped, never probed.
        false
    }
    fn probe(&mut self, label: &str) -> std::result::Result<Usage, String> {
        let account = self.account(label).ok_or("unknown account")?.clone();
        crate::usage::fresh_read(self.store, &account).ok_or_else(|| "probe failed".to_owned())
    }
    fn send(&mut self, label: &str, model: &str) -> Sent {
        let Some(account) = self.account(label).cloned() else {
            return Sent::default();
        };
        let Ok(profile) = self.store.profile(account.provider, &account.label) else {
            return Sent::default();
        };
        send_prompt(&profile, model, crate::now(), |root| {
            Provider::Agy.command_with_bin(root, self.store.agy_program())
        })
    }
    fn save(&mut self, ledger: &Ledger) -> Result<()> {
        let _lock = self.store.lock()?;
        store::json_write(&ledger_path(self.store), ledger)
    }
    fn pause(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Sends one prompt with the profile's access token alone, in a throwaway
/// root: paid credits off, no model provider override, a scrubbed
/// environment, bounded output and a hard deadline. Nothing of the
/// profile's is written.
fn send_prompt(
    profile: &Path,
    model: &str,
    at: u64,
    make_command: impl Fn(&Path) -> Command,
) -> Sent {
    todo!("agy keeper: not yet")
}

fn run_bounded(command: &mut Command, root: &Path, deadline: Duration) -> Sent {
    todo!("agy keeper: not yet")
}

/// Whether a run's output says money was (or would be) involved. A
/// successful turn's reply is the model's free text and isn't judged; a
/// failed run's output, and any mention of AI credits, is.
fn failed_with_money(stdout: &[u8], stderr: &[u8], exit_status: Option<i32>) -> bool {
    todo!("agy keeper: not yet")
}

#[cfg(test)]
mod tests;
