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
/// The least time between two checks of one identity, on top of the UTC
/// day: a check late one day and early the next is still too soon.
pub const MIN_GAP: u64 = 20 * 3600;

/// Whether `model` is a plain Gemini Flash chat model: never Pro, never a
/// third-party model, never an image, speech or preview variant.
pub fn valid_model(model: &str) -> bool {
    let Some(rest) = model.strip_prefix("gemini-") else {
        return false;
    };
    let Some((version, variant)) = rest.split_once("-flash") else {
        return false;
    };
    let version_ok = !version.is_empty()
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    version_ok
        && matches!(
            variant,
            "" | "-low" | "-medium" | "-high" | "-extra-low" | "-lite"
        )
}

/// What the keeper may do; from the provider's auto settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub mode: KeepWeekly,
    pub host: Option<String>,
    /// The designated host's /etc/machine-id; both it and the host name
    /// must match.
    pub machine_id: Option<String>,
    pub model: String,
}
impl Settings {
    pub fn from_auto(auto: &Auto) -> Self {
        Self {
            mode: auto.keep_weekly,
            host: auto.keep_weekly_host.clone(),
            machine_id: auto.keep_weekly_machine_id.clone(),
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
    usage
        .windows
        .iter()
        .find(|w| w.name == WEEKLY)
        .map(|w| w.resets_at.is_some_and(|reset| reset > at))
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
    /// An earlier prompt succeeded but no weekly reset appeared after it:
    /// the keeper gives up on this account until `keep-weekly off`.
    NoWindowAfterSend,
    /// The keeper's settings changed (turned off, another host or model)
    /// during the run; nothing more was read or sent.
    SettingsChanged,
    /// The prompt went through, but the read after it failed: whether a
    /// window started is unknown until the next eligible check.
    Unverified,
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
            Self::NoWindowAfterSend => "no-window-after-send",
            Self::SettingsChanged => "settings-changed",
            Self::Unverified => "unverified",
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
    /// A successful prompt left no weekly reset; no more prompts until
    /// `keep-weekly off`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub gave_up: bool,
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
    /// The keeper's settings as stored now, read again under the store
    /// lock before each prompt.
    fn settings(&mut self) -> Result<Settings>;
}

/// This machine, as the keeper's designation names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    pub hostname: String,
    pub machine_id: String,
}
impl Machine {
    pub fn here() -> Self {
        Self::read(
            Path::new("/proc/sys/kernel/hostname"),
            Path::new("/etc/machine-id"),
            std::env::var("ASWAP_MACHINE_ID").ok(),
        )
    }
    /// This machine from its host name and machine id files. The file's id
    /// wins; only a machine without one (a container, a build sandbox) is
    /// named by `fallback` (ASWAP_MACHINE_ID), and only by a valid id. An
    /// unknown id is empty, and an empty id designates nothing.
    pub fn read(hostname: &Path, machine_id: &Path, fallback: Option<String>) -> Self {
        let read = |path: &Path| {
            std::fs::read_to_string(path)
                .map(|value| value.trim().to_owned())
                .unwrap_or_default()
        };
        let machine_id = Some(read(machine_id))
            .filter(|id| !id.is_empty())
            .or(fallback)
            .map(|id| id.trim().to_ascii_lowercase())
            .filter(|id| valid_machine_id(id))
            .unwrap_or_default();
        Self {
            hostname: read(hostname),
            machine_id,
        }
    }
    /// Whether these settings designate this machine: its host name and
    /// its machine id, both known.
    pub fn designated(&self, settings: &Settings) -> bool {
        !self.hostname.is_empty()
            && !self.machine_id.is_empty()
            && settings.host.as_deref() == Some(self.hostname.as_str())
            && settings.machine_id.as_deref() == Some(self.machine_id.as_str())
    }
}
/// A machine id as /etc/machine-id holds it: 32 hexadecimal digits.
pub fn valid_machine_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}
/// Whether a re-read of the settings is still the run `planned`: same
/// mode, host, machine and model.
fn unchanged(planned: &Settings, now: &Settings) -> bool {
    now == planned
}
/// Whether a re-read of the settings still allows the prompt `settings`
/// planned.
fn still_allowed(planned: &Settings, now: &Settings) -> bool {
    now.mode == KeepWeekly::On
        && now.host == planned.host
        && now.machine_id == planned.machine_id
        && now.model == planned.model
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
    here: &Machine,
    candidates: Vec<Candidate>,
    ledger: &mut Ledger,
    at: u64,
) -> Result<Run> {
    if settings.mode == KeepWeekly::Off {
        return Ok(Run::Off);
    }
    if !here.designated(settings) {
        return Ok(Run::NotDesignated {
            host: here.hostname.clone(),
        });
    }
    if let Some(reason) = &ledger.halted {
        return Ok(Run::Halted {
            reason: reason.clone(),
        });
    }
    if !valid_model(&settings.model) {
        return Err(Error(
            "agy keep-weekly model must be a Gemini Flash model, such as gemini-3.8-flash-low",
        ));
    }
    let today = day(at);
    // Group aliases: one identity, one check. Within a group, a live login
    // first (it needs no renewal), then by label.
    let mut groups: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
    let mut results = Vec::new();
    for candidate in candidates {
        match candidate.key.clone() {
            Some(key) => groups.entry(key).or_default().push(candidate),
            None => results.push(Report {
                label: candidate.label,
                skipped: Some("identity-unknown".into()),
                outcome: None,
            }),
        }
    }
    let mut sent_one = false;
    for (key, mut group) in groups {
        group.sort_by(|a, b| {
            (a.access != Access::Live, &a.label).cmp(&(b.access != Access::Live, &b.label))
        });
        let chosen = group.remove(0);
        for alias in &group {
            results.push(Report {
                label: alias.label.clone(),
                skipped: Some(format!("alias of {}", chosen.label)),
                outcome: None,
            });
        }
        let entry = ledger.accounts.get(&key);
        let too_soon = if entry.and_then(|e| e.day.as_deref()) == Some(today.as_str()) {
            Some("checked today")
        } else if entry
            .and_then(|e| e.last.as_ref())
            .is_some_and(|last| at < last.at.saturating_add(MIN_GAP))
        {
            Some("checked within 20 h")
        } else {
            None
        };
        if let Some(reason) = too_soon {
            results.push(Report {
                label: chosen.label,
                skipped: Some(reason.into()),
                outcome: None,
            });
            continue;
        }
        let gave_up = entry.is_some_and(|e| e.gave_up);
        // The day is taken now: whatever happens next, no second try today.
        ledger.accounts.entry(key.clone()).or_default().day = Some(today.clone());
        let mut record = Record {
            at,
            label: chosen.label.clone(),
            resets_before: weekly_reset(&chosen.cache.usage),
            ..Default::default()
        };
        let in_use = chosen.sessions > 0 || group.iter().any(|a| a.sessions > 0);
        let outcome = if gave_up {
            Some(Outcome::NoWindowAfterSend)
        } else if in_use {
            Some(Outcome::InUse)
        } else if chosen.cache.limit_block(at).is_some() {
            Some(Outcome::Limited)
        } else if chosen.cache.failures > 0
            && chosen.cache.next_poll_at > at
            // An aged-out token backs reads off too; renewal decides that.
            && chosen.cache.error.as_deref() != Some("agy-usage-access-stale")
        {
            Some(Outcome::Backoff)
        } else if weekly_active(&chosen.cache.usage, at) == Some(true) {
            // A window that runs can't end before its reset: no read needed.
            Some(Outcome::WindowActive)
        } else if chosen.access == Access::Missing {
            Some(Outcome::AuthUnavailable)
        } else if chosen.access == Access::Stale && !port.renew(&chosen.label) {
            // A stale login is never probed: agy would prompt for a login.
            Some(Outcome::AccessStale)
        } else {
            None
        };
        if let Some(outcome) = outcome {
            record.outcome = Some(outcome);
            finish(port, ledger, &key, record, &mut results)?;
            continue;
        }
        // Turned off or changed during the run: read nothing more either.
        if !unchanged(settings, &port.settings()?) {
            record.outcome = Some(Outcome::SettingsChanged);
            finish(port, ledger, &key, record, &mut results)?;
            break;
        }
        let probed = port.probe(&chosen.label);
        let usage = match probed {
            Ok(usage) => usage,
            Err(_) => {
                record.outcome = Some(Outcome::ProbeFailed);
                finish(port, ledger, &key, record, &mut results)?;
                continue;
            }
        };
        record.resets_before = weekly_reset(&usage);
        match weekly_active(&usage, at) {
            None => record.outcome = Some(Outcome::NoGeminiWindow),
            Some(true) => record.outcome = Some(Outcome::WindowActive),
            Some(false) if settings.mode == KeepWeekly::DryRun => {
                record.outcome = Some(Outcome::WouldSend);
                record.model = Some(settings.model.clone());
            }
            Some(false) => {
                if sent_one {
                    port.pause(SPACING);
                }
                // Turned off, moved or changed while this run went on:
                // send nothing more.
                if !still_allowed(settings, &port.settings()?) {
                    record.outcome = Some(Outcome::SettingsChanged);
                    finish(port, ledger, &key, record, &mut results)?;
                    break;
                }
                sent_one = true;
                record.model = Some(settings.model.clone());
                record.outcome = Some(Outcome::Pending);
                ledger.record(&key, record.clone());
                port.save(ledger)?;
                let sent = port.send(&chosen.label, &settings.model);
                record.exit_status = sent.exit_status;
                record.stdout_bytes = Some(sent.stdout_bytes);
                record.stderr_bytes = Some(sent.stderr_bytes);
                record.outcome = Some(if !sent.started {
                    Outcome::StartFailed
                } else if sent.money {
                    Outcome::Refused
                } else if sent.timed_out {
                    Outcome::Timeout
                } else if sent.exit_status == Some(0) {
                    Outcome::Sent
                } else {
                    Outcome::SendFailed
                });
                if sent.money {
                    ledger.halted = Some(format!("agy:{} output mentioned money", chosen.label));
                }
                let after = sent.started.then(|| port.probe(&chosen.label));
                record.resets_after = after
                    .as_ref()
                    .and_then(|read| read.as_ref().ok())
                    .and_then(weekly_reset);
                if record.outcome == Some(Outcome::Sent) {
                    match after {
                        // A prompt that went through but, by a good read,
                        // started no window won't do better tomorrow: stop
                        // asking this account.
                        Some(Ok(_)) if record.resets_after.is_none_or(|reset| reset <= at) => {
                            ledger.accounts.entry(key.clone()).or_default().gave_up = true;
                        }
                        Some(Ok(_)) => {}
                        // The read after it failed: unknown, checked again
                        // on the next eligible day.
                        _ => record.outcome = Some(Outcome::Unverified),
                    }
                }
            }
        }
        let halted = ledger.halted.is_some();
        finish(port, ledger, &key, record, &mut results)?;
        if halted {
            break;
        }
    }
    results.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(Run::Checked {
        mode: settings.mode.as_str().into(),
        results,
    })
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
/// Sets the mode. `off` also clears a halt and every account the keeper
/// gave up on. Caller holds the store lock.
pub fn set_mode(
    store: &Store,
    provider: Provider,
    settings: &mut Auto,
    mode: KeepWeekly,
) -> Result<()> {
    if provider != Provider::Agy {
        return Err(Error("keep-weekly is only for agy accounts"));
    }
    settings.keep_weekly = mode;
    if mode == KeepWeekly::Off {
        let mut ledger = load(store)?;
        let mut changed = ledger.halted.take().is_some();
        for entry in ledger.accounts.values_mut() {
            changed |= std::mem::take(&mut entry.gave_up);
        }
        if changed {
            store::json_write(&ledger_path(store), &ledger)?;
        }
    }
    Ok(())
}

/// The keeper's state for `status --json`: settings, halt and the last
/// result per account label.
pub fn summary(store: &Store, auto: &Auto, accounts: &[Account], at: u64) -> serde_json::Value {
    let settings = Settings::from_auto(auto);
    let ledger = {
        let Ok(_lock) = store.lock() else {
            return serde_json::json!({"error": "store busy"});
        };
        match load(store) {
            Ok(ledger) => ledger,
            Err(err) => return serde_json::json!({"error": err.to_string()}),
        }
    };
    let rows: Vec<_> = accounts
        .iter()
        .filter(|a| a.provider == Provider::Agy)
        .map(|a| {
            let entry = identity_key(store, a).and_then(|k| ledger.last_for(&k).cloned());
            let checked_today = entry
                .as_ref()
                .and_then(|e| e.day.as_deref())
                .is_some_and(|d| d == day(at));
            let after_day = if checked_today { next_day(at) } else { at };
            let after_gap = entry
                .as_ref()
                .and_then(|e| e.last.as_ref())
                .map_or(0, |last| last.at.saturating_add(MIN_GAP));
            let gave_up = entry.as_ref().is_some_and(|e| e.gave_up);
            serde_json::json!({
                "label": a.label,
                "gave_up": gave_up,
                "last": entry.and_then(|e| e.last),
                "next_check_at": after_day.max(after_gap),
            })
        })
        .collect();
    serde_json::json!({
        "mode": settings.mode.as_str(),
        "host": settings.host,
        "model": settings.model,
        "halted": ledger.halted,
        "accounts": rows,
    })
}
/// Terminal lines for `status`: nothing while the keeper is off and has
/// never run.
pub fn status_lines(summary: &serde_json::Value, at: u64) -> Vec<String> {
    let mode = summary["mode"].as_str().unwrap_or("off");
    let rows = summary["accounts"].as_array().cloned().unwrap_or_default();
    let ran = rows.iter().any(|r| !r["last"].is_null());
    if mode == "off" && !ran && summary["halted"].is_null() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "agy keep-weekly {mode} · host {} · model {}",
        summary["host"].as_str().unwrap_or("none"),
        summary["model"].as_str().unwrap_or(MODEL),
    )];
    if let Some(reason) = summary["halted"].as_str() {
        lines.push(format!("  halted: {reason}"));
    }
    let when = |t: u64| {
        chrono::DateTime::from_timestamp(i64::try_from(t).unwrap_or(0), 0)
            .map(|d| d.format("%Y-%m-%d %H:%MZ").to_string())
            .unwrap_or_default()
    };
    for row in rows {
        let label = row["label"].as_str().unwrap_or_default();
        let last = &row["last"];
        let what = if last.is_null() {
            "never checked".to_owned()
        } else {
            let mut text = format!(
                "{} {}",
                when(last["at"].as_u64().unwrap_or(0)),
                last["outcome"].as_str().unwrap_or("unknown")
            );
            if let Some(reset) = last["resets_after"]
                .as_u64()
                .or_else(|| last["resets_before"].as_u64())
            {
                text.push_str(&format!(", weekly resets {}", when(reset)));
            }
            text
        };
        let next = row["next_check_at"].as_u64().unwrap_or(at);
        let next = if next <= at {
            "next check: next run".to_owned()
        } else {
            format!("next check {}", when(next))
        };
        let next = if row["gave_up"] == true {
            "no window after a prompt; `keep-weekly off` to retry".to_owned()
        } else {
            next
        };
        lines.push(format!("  {label}: {what} · {next}"));
    }
    lines
}

/// This machine's host name.
pub fn hostname() -> String {
    Machine::here().hostname
}
/// This machine's /etc/machine-id.
pub fn machine_id() -> String {
    Machine::here().machine_id
}

fn identity_key(store: &Store, account: &Account) -> Option<String> {
    let profile = store.profile(account.provider, &account.label).ok()?;
    crate::identity::read(account.provider, &profile)
        .ok()?
        .lock_key()
}

/// One keeper run: the designated host only, one at a time.
pub fn tick(store: &Store) -> Result<Run> {
    let (auto, accounts) = {
        let _lock = store.lock()?;
        let state = store.load()?;
        (
            state.auto.get(&Provider::Agy).cloned().unwrap_or_default(),
            state
                .accounts
                .into_iter()
                .filter(|a| a.provider == Provider::Agy)
                .collect::<Vec<_>>(),
        )
    };
    let settings = Settings::from_auto(&auto);
    let here = Machine::here();
    // Off and other machines read nothing.
    if settings.mode == KeepWeekly::Off {
        return Ok(Run::Off);
    }
    if !here.designated(&settings) {
        return Ok(Run::NotDesignated {
            host: here.hostname,
        });
    }
    let Some(_exclusive) = exclusive(store)? else {
        return Ok(Run::Busy);
    };
    let at = crate::now();
    let (candidates, mut ledger) = {
        let _lock = store.lock()?;
        let candidates = accounts
            .iter()
            .map(|a| candidate(store, a, at))
            .collect::<Result<Vec<_>>>()?;
        (candidates, load(store)?)
    };
    step(
        &mut StorePort { store, accounts },
        &settings,
        &here,
        candidates,
        &mut ledger,
        at,
    )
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
    let access = access(&profile, at);
    Ok(Candidate {
        label: account.label.clone(),
        key: identity_key(store, account),
        sessions: crate::live::count(store, account)?,
        access,
        cache,
    })
}

/// Whether the profile's login can be used now: only its expiry and
/// whether tokens are present are looked at.
fn access(profile: &Path, at: u64) -> Access {
    let login: Option<serde_json::Value> =
        store::json_read(&profile.join(crate::agy::AUTH_FILE)).ok();
    match login {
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
    }
}

/// The held keeper lock, unlocked explicitly when dropped: a process forked
/// meanwhile (the keeper's own agy prompt) shares the open file until it
/// execs, and closing ours alone would leave the lock held through it.
struct KeeperLock(std::fs::File);
impl Drop for KeeperLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

fn exclusive(store: &Store) -> Result<Option<KeeperLock>> {
    use fs2::FileExt;
    use std::os::unix::fs::OpenOptionsExt;
    let path = store.root.join("agy-keeper.lock");
    store::no_links(&path)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .safe("cannot open the agy keeper lock")?;
    Ok(file
        .try_lock_exclusive()
        .is_ok()
        .then_some(KeeperLock(file)))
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
    fn renew(&mut self, label: &str) -> bool {
        // agy's own prompt-free renewal (its locks, cooldown, revocation
        // memory and newer-only write-back). Whatever it answers, only a
        // login that is live now counts: a stale one is never probed.
        let Some(account) = self.account(label).cloned() else {
            return false;
        };
        let _ = crate::agy::renew(self.store, &account, crate::now());
        self.store
            .profile(account.provider, &account.label)
            .is_ok_and(|profile| access(&profile, crate::now()) == Access::Live)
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
    fn settings(&mut self) -> Result<Settings> {
        let _lock = self.store.lock()?;
        let state = self.store.load()?;
        Ok(Settings::from_auto(
            &state.auto.get(&Provider::Agy).cloned().unwrap_or_default(),
        ))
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
    let failed = Sent::default();
    if !valid_model(model) {
        return failed;
    }
    let Ok(login) = store::json_read::<serde_json::Value>(&profile.join(crate::agy::AUTH_FILE))
    else {
        return failed;
    };
    if !crate::agy::auth_valid(&login)
        || crate::agy::expires_at(&login).is_none_or(|e| e <= at.saturating_add(ACCESS_MARGIN))
    {
        return failed;
    }
    let Some(access) = login
        .pointer("/token/access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return failed;
    };
    // Access only: agy can't renew (or rotate) anything from this root.
    let mut auth = serde_json::json!({
        "auth_method": login["auth_method"],
        "token": {"access_token": access, "expiry": login["token"]["expiry"]},
    });
    if let Some(kind) = login
        .pointer("/token/token_type")
        .and_then(serde_json::Value::as_str)
    {
        auth["token"]["token_type"] = serde_json::Value::from(kind);
    }
    if let Some(email) = crate::agy::email(&login) {
        auth["id_token_email"] = serde_json::Value::from(email);
    }
    let Ok(temporary) = tempfile::tempdir() else {
        return failed;
    };
    let root = temporary.path();
    let gemini = root.join(".gemini");
    let settings = serde_json::json!({"useG1Credits": false});
    let directories = [
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_CACHE_HOME", ".cache"),
        ("XDG_STATE_HOME", ".local/state"),
        ("XDG_RUNTIME_DIR", "run"),
        ("TMPDIR", "tmp"),
    ];
    let prepared = store::json_write(
        &gemini.join(crate::agy::APP).join("settings.json"),
        &settings,
    )
    .and_then(|()| crate::agy::check_view_settings(&gemini))
    .and_then(|()| {
        directories
            .iter()
            .try_for_each(|(_, name)| store::private_dir(&root.join(name)))
    })
    .and_then(|()| store::json_write(&gemini.join(crate::agy::AUTH_FILE), &auth));
    if prepared.is_err() {
        return failed;
    }
    let mut command = make_command(&gemini);
    let program = command.get_program().to_owned();
    command.env_clear().current_dir(root).env("HOME", root);
    command.env("ASWAP_AGY_BIN", program);
    command.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    command.env("AGY_SYSTEMD_SCOPE", "1");
    for key in ["PATH", "SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for (key, name) in directories {
        command.env(key, root.join(name));
    }
    command.args([
        "--settings".to_owned(),
        settings.to_string(),
        format!("--model={model}"),
        "--output-format=json".to_owned(),
        format!("--print-timeout={PRINT_TIMEOUT}"),
        "-p".to_owned(),
        PROMPT.to_owned(),
    ]);
    run_bounded(&mut command, root, SEND_DEADLINE)
}

/// The prompt's process: its own process group, so a deadline kills
/// whatever agy started too, and killed with the thread that runs it, so
/// an aswap killed mid-prompt (a systemd timeout, the OOM killer) can't
/// leave agy running.
fn guarded(command: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    // SAFETY: getpid is async-signal-safe and called before the fork.
    let parent = unsafe { libc::getpid() };
    command.process_group(0);
    // SAFETY: the hook only calls prctl, getppid and _exit, all
    // async-signal-safe, between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent died before prctl took effect: don't run at all.
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        })
    };
    command
}

fn run_bounded(command: &mut Command, root: &Path, deadline: Duration) -> Sent {
    let mut sent = Sent::default();
    let (Ok(mut stdout), Ok(mut stderr)) =
        (tempfile::tempfile_in(root), tempfile::tempfile_in(root))
    else {
        return sent;
    };
    let (Ok(out), Ok(err)) = (stdout.try_clone(), stderr.try_clone()) else {
        return sent;
    };
    let Ok(mut child) = guarded(command.stdin(Stdio::null()).stdout(out).stderr(err)).spawn()
    else {
        return sent;
    };
    let group = i32::try_from(child.id()).unwrap_or(0);
    sent.started = true;
    let end = Instant::now() + deadline;
    // Wait without reaping (WNOWAIT): while agy is an unreaped zombie its
    // process group id can't be reused, so killing the group below reaches
    // only what agy started.
    let exited = || {
        // SAFETY: siginfo_t is plain data; waitid only writes it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        // SAFETY: waits for our own child by its pid, without reaping it.
        let done = unsafe { libc::waitid(libc::P_PID, group as libc::id_t, &mut info, flags) };
        // SAFETY: si_pid is set by waitid for an exited child, zero otherwise.
        done == 0 && unsafe { info.si_pid() } != 0
    };
    let finished = group > 0
        && loop {
            if exited() {
                break true;
            }
            if Instant::now() >= end {
                break false;
            }
            let too_big = |f: &std::fs::File| f.metadata().map_or(true, |m| m.len() > MAX_OUTPUT);
            if too_big(&stdout) || too_big(&stderr) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
    // agy is exited-but-unreaped or still running: either way it still
    // holds its group id, so this reaches agy's group and no one else.
    if group > 0 {
        // SAFETY: killpg signals only the group agy leads.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    }
    if !finished {
        sent.timed_out = true;
        let _ = child.kill();
    }
    match child.wait() {
        Ok(status) if finished => sent.exit_status = status.code(),
        _ => {}
    }
    let read = |file: &mut std::fs::File| {
        let mut bytes = Vec::new();
        let _ = file.rewind();
        let _ = file.take(MAX_OUTPUT).read_to_end(&mut bytes);
        let len = file.metadata().map_or(bytes.len() as u64, |m| m.len());
        (bytes, len)
    };
    let (out, out_len) = read(&mut stdout);
    let (err, err_len) = read(&mut stderr);
    sent.stdout_bytes = out_len;
    sent.stderr_bytes = err_len;
    sent.money = failed_with_money(&out, &err, sent.exit_status);
    sent
}

/// Whether a run's output says money was (or would be) involved. A
/// successful turn's reply is the model's free text and isn't judged; a
/// failed run's output, and any mention of AI credits, is.
fn failed_with_money(stdout: &[u8], stderr: &[u8], exit_status: Option<i32>) -> bool {
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    let credits = |text: &str| {
        let lower = text.to_lowercase();
        lower.contains("ai credits")
            || lower.contains("credits balance")
            || lower.contains("g1 credit")
    };
    let succeeded = exit_status == Some(0)
        && serde_json::from_str::<serde_json::Value>(&stdout)
            .is_ok_and(|v| v["status"].as_str() == Some("SUCCESS"));
    credits(&stdout)
        || credits(&stderr)
        || (!succeeded
            && (crate::reset::mentions_money(&stdout) || crate::reset::mentions_money(&stderr)))
}

#[cfg(test)]
mod tests;
