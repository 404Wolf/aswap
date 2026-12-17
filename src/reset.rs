//! Opt-in redemption of Codex usage-limit reset credits.
//!
//! A Codex account can hold earned, expiring "usage limit reset" credits (in
//! the Codex TUI: `/usage`, then "Redeem reset"). Redeeming one resets that
//! account's eligible windows. The credits are a limited allowance, so aswap
//! spends one only when every usable Codex account is out of usage (see
//! `guard`), and then on the account whose quota would come back by itself
//! the latest, the one that would otherwise stay blocked longest.
//!
//! Each redemption is journaled (`codex-resets.journal`, append-only, fsynced)
//! before it is sent, with its idempotency key; a request whose outcome is
//! unknown is paused, never forgotten or re-keyed (audit findings F1-F6).
//!
//! [`decide`] is the pure rule. [`step`] runs one decision against a [`Port`]
//! (usage reads, the redeem call and persistence), which tests replace with a
//! fake. [`tick`] wires the port to the store and the Codex app-server; it
//! calls the same `account/rateLimitResetCredit/consume` request the Codex
//! TUI makes.
use crate::{
    Error, Result, Safe,
    provider::Provider,
    store::{self, Account, Auto, AutoReset, Store},
    usage::{self, Cached, ResetCredit},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{path::PathBuf, time::Duration};

/// No new decision for this long after a redemption that may have spent a credit.
pub const COOLDOWN: u64 = 3600;
/// Redeem attempts for one decision before giving up until that weekly window passes.
pub const MAX_ATTEMPTS: u32 = 3;
/// First retry delay after a failed attempt; doubles per attempt.
pub const RETRY_BASE: u64 = 900;
/// Records kept in the reset log.
pub const HISTORY: usize = 50;
/// The app-server bounds its backend call at 10 s; wait a little longer.
const RPC_TIMEOUT: Duration = Duration::from_secs(20);
const METHOD: &str = "account/rateLimitResetCredit/consume";

/// What aswap would redeem, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ResetDecision {
    pub label: String,
    #[serde(skip)]
    pub credit_id: String,
    pub weekly_resets_at: u64,
    pub credit_expires_at: Option<u64>,
    pub reason: String,
}

/// Why no reset is made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
pub enum Hold {
    /// `auto_reset` is off.
    Off,
    /// Only Codex has usage-limit resets.
    Unsupported,
    /// A sync follower never redeems; the refresh owner decides.
    Follower,
    /// A reset offer or response mentioned money, or resets in a row never
    /// restored quota; cleared by `reset off`.
    Halted,
    NoAccounts,
    Cooldown {
        until: u64,
    },
    /// The last redemption's account hasn't read usable yet: no other
    /// reset until it does, or its re-reads give up.
    Verifying {
        label: String,
    },
    /// This account's usage, or its weekly window, is unknown or stale.
    UsageUnknown {
        label: String,
    },
    /// This account still has weekly usage left.
    Headroom {
        label: String,
    },
    /// No eligible account holds an available reset credit.
    NoCredit,
    /// The fresh pre-redeem read no longer selects the same account.
    Changed {
        label: String,
    },
    /// A paused redemption is unresolved; see [`Pending::paused`].
    Unresolved {
        label: String,
    },
    /// Whether this account has a usable reset credit isn't known (only a
    /// count, or no count), and it could outrank the best known candidate.
    AvailabilityUnknown {
        label: String,
    },
}

/// One reset-log entry. Idempotency keys and credit ids are never recorded here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub at: u64,
    pub label: String,
    /// `dry-run`, `reset`, `already-redeemed`, `nothing-to-reset`, `no-credit`,
    /// `failed`, `gave-up`, `unconfirmed`, `refused` or `refused-response`.
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_resets_at: Option<u64>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre: Option<Snapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post: Option<Snapshot>,
}
impl Record {
    /// Whether this attempt may have spent a credit, which starts the cooldown.
    fn may_have_spent(&self) -> bool {
        matches!(
            self.outcome.as_str(),
            "reset"
                | "already-redeemed"
                | "reconciled"
                | "gave-up"
                | "unconfirmed"
                | "paused"
                | "refused-response"
        )
    }
}

/// The quota around a redemption, without identity or credit ids.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub windows: Vec<SnapshotWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_resets: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotWindow {
    pub name: String,
    pub used_percent: f64,
    pub resets_at: Option<u64>,
}
impl Snapshot {
    pub fn of(cache: &Cached) -> Self {
        Self {
            windows: cache
                .usage
                .windows
                .iter()
                .map(|w| SnapshotWindow {
                    name: w.name.clone(),
                    used_percent: w.used_percent,
                    resets_at: w.resets_at,
                })
                .collect(),
            available_resets: cache.usage.available_usage_resets,
        }
    }
}

/// A redemption persisted before its request, so a retry after a crash or
/// timeout reuses the idempotency key and cannot spend a second credit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub label: String,
    pub credit_id: String,
    pub idempotency_key: String,
    pub weekly_resets_at: u64,
    pub reason: String,
    pub started_at: u64,
    pub attempts: u32,
    pub retry_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre: Option<Snapshot>,
    /// Why sending stopped while the outcome is still unknown. A paused
    /// redemption is kept, with its key, until `reset retry` resends it (same
    /// key) or `reset dismiss` drops it: aswap never forgets a request that
    /// may have spent a credit, and never replaces it with a new key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<String>,
    /// Set by `reset retry`: the user asked to finish this attempted
    /// redemption. Its key is resent as it is, without the checks a new
    /// spend needs (quota back, window passed, credit expired): resending a
    /// key that already succeeded only answers `alreadyRedeemed`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reconcile: bool,
    /// When the last attempt was sent. A lost reply reconciled later is
    /// stamped with it: the credit was spent then, not when it was noticed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<u64>,
}

/// One append-only journal event (`codex-resets.journal`, fsynced per line).
/// The journal holds keys and credit ids (needed to finish a redemption) and
/// is never shown; the snapshot log is rebuilt from it on load.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum Event {
    /// A redemption is decided; nothing sent yet.
    Intent { at: u64, pending: Pending },
    /// Attempt `n` is about to be sent.
    Attempt { at: u64, key: String, n: u32 },
    /// Codex answered: reset, already-redeemed, nothing-to-reset, no-credit
    /// or refused-response. Final.
    Outcome {
        at: u64,
        key: String,
        outcome: String,
    },
    /// Sending stopped with the outcome unknown; the key is kept.
    Paused { at: u64, key: String, why: String },
    /// `reset retry`: sending may resume, with the same key.
    Resumed { at: u64, key: String },
    /// Dropped before anything was sent. Final.
    Dropped { at: u64, key: String, why: String },
    /// `reset dismiss`: the user dropped an unresolved redemption. Final.
    Dismissed { at: u64, key: String },
    /// After a redemption, a fresh read shows the account usable again.
    /// Waiting supervisors wake on this, not on the outcome: the outcome is
    /// journaled before the account's usage cache is fresh.
    Recovered { at: u64, key: String, label: String },
    /// Resets halted: an offer or a response mentioned money. Holds until a
    /// later Unhalted.
    Halted { at: u64, why: String },
    /// `reset off` cleared a halt.
    Unhalted { at: u64 },
    /// Post-reset re-reads stopped without a usable reading (out of tries,
    /// or the weekly window ended). Waiters keep their own schedule.
    Unverified {
        at: u64,
        key: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        why: String,
    },
}
impl Event {
    fn key(&self) -> &str {
        match self {
            Self::Intent { pending, .. } => &pending.idempotency_key,
            Self::Attempt { key, .. }
            | Self::Outcome { key, .. }
            | Self::Paused { key, .. }
            | Self::Resumed { key, .. }
            | Self::Dropped { key, .. }
            | Self::Dismissed { key, .. }
            | Self::Recovered { key, .. }
            | Self::Unverified { key, .. } => key,
            Self::Halted { .. } | Self::Unhalted { .. } => "",
        }
    }
}
/// The redemption the journal leaves unresolved, if any: its last intent,
/// with the attempts and pause since, unless an outcome, a drop or a dismiss
/// ended it. Lines that don't parse (a torn last write) are skipped.
pub fn unresolved(journal: &str) -> Option<Pending> {
    replay(journal).0
}
/// The unresolved redemption, and the keys the journal shows ended, each
/// with the intent it ended and its final event.
type Closed = std::collections::BTreeMap<String, (Pending, Event)>;
fn replay(journal: &str) -> (Option<Pending>, Closed) {
    let mut closed = Closed::new();
    let mut intents: std::collections::BTreeMap<String, Pending> = Default::default();
    let mut open: Option<Pending> = None;
    for line in journal.lines() {
        let Ok(event) = serde_json::from_str::<Event>(line) else {
            continue;
        };
        match event {
            Event::Intent { pending, .. } => {
                intents.insert(pending.idempotency_key.clone(), pending.clone());
                open = Some(pending)
            }
            ref other => {
                if matches!(
                    other,
                    Event::Outcome { .. } | Event::Dropped { .. } | Event::Dismissed { .. }
                ) && let Some(intent) = intents.get(other.key())
                {
                    closed.insert(other.key().to_owned(), (intent.clone(), other.clone()));
                }
                let Some(pending) = open.as_mut().filter(|p| p.idempotency_key == other.key())
                else {
                    continue;
                };
                match other {
                    Event::Attempt { n, at, .. } => {
                        pending.attempts = pending.attempts.max(*n);
                        pending.last_attempt_at = pending.last_attempt_at.max(Some(*at));
                    }
                    Event::Paused { why, .. } => pending.paused = Some(why.clone()),
                    Event::Resumed { .. } => {
                        pending.paused = None;
                        pending.reconcile = true;
                    }
                    Event::Recovered { .. }
                    | Event::Unverified { .. }
                    | Event::Halted { .. }
                    | Event::Unhalted { .. } => {}
                    _ => open = None,
                }
            }
        }
    }
    (open, closed)
}

/// An account not to redeem for again before its weekly window resets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skip {
    pub label: String,
    pub until: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DryRunMark {
    pub label: String,
    pub weekly_resets_at: u64,
}

/// Persistent reset state for Codex (`codex-resets.json` in the store).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResetLog {
    pub pending: Option<Pending>,
    pub history: Vec<Record>,
    pub skipped: Vec<Skip>,
    /// Why resets stopped; set when an offer or response mentions money.
    pub halted: Option<String>,
    pub last_dry_run: Option<DryRunMark>,
    /// A redemption whose account hasn't yet read usable: re-read on a
    /// short backoff (never a new spend) until it does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifying: Option<Verifying>,
    /// Redeemed resets in a row, pool-wide, whose account never read usable
    /// afterwards. At [`UNVERIFIED_HALT`] resets halt.
    pub unverified_streak: u32,
}
/// Resets in a row that never restored quota before resets halt.
pub const UNVERIFIED_HALT: u32 = 2;
/// Why a verification ended because its account is gone (not a failed reset).
const ACCOUNT_REMOVED: &str = "account removed";
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verifying {
    pub label: String,
    pub key: String,
    pub next_at: u64,
    pub tries: u32,
    /// Stop re-reading after this (the account's weekly window end).
    pub until: u64,
    /// When the reset was redeemed: a reading from before it is due.
    #[serde(default)]
    pub since: u64,
}
impl ResetLog {
    fn push(&mut self, record: Record) {
        self.history.push(record);
        let excess = self.history.len().saturating_sub(HISTORY);
        self.history.drain(..excess);
    }
    fn cooldown_until(&self) -> Option<u64> {
        self.history
            .iter()
            .rev()
            .find(|r| r.may_have_spent())
            .map(|r| r.at.saturating_add(COOLDOWN))
    }
    fn skipped(&self, label: &str, at: u64) -> bool {
        self.skipped
            .iter()
            .any(|s| s.label == label && s.until > at)
    }
    fn skip(&mut self, label: &str, until: u64) {
        self.skipped.retain(|s| s.label != label);
        self.skipped.push(Skip {
            label: label.to_owned(),
            until,
        });
    }
    fn prune(&mut self, at: u64) {
        self.skipped.retain(|s| s.until > at);
    }
    /// Stops a pending redemption for `why`. One never sent is dropped. One
    /// that was sent may have spent a credit, so it is kept, paused, with its
    /// key: only `reset retry` (same key) or `reset dismiss` ends it. Returns
    /// the journal event for it.
    fn abandon(&mut self, mut pending: Pending, why: &str, at: u64) -> Event {
        let key = pending.idempotency_key.clone();
        if pending.attempts == 0 {
            self.pending = None;
            self.push(Record {
                at,
                label: pending.label.clone(),
                outcome: "abandoned".into(),
                weekly_resets_at: Some(pending.weekly_resets_at),
                reason: format!("dropped a redeem request before sending it: {why}"),
                pre: pending.pre.take(),
                post: None,
            });
            return Event::Dropped {
                at,
                key,
                why: why.to_owned(),
            };
        }
        if pending.paused.is_none() {
            self.push(Record {
                at,
                label: pending.label.clone(),
                outcome: "paused".into(),
                weekly_resets_at: Some(pending.weekly_resets_at),
                reason: format!(
                    "a redeem request got no answer and is kept, with its key, until `reset retry` or `reset dismiss`: {why}"
                ),
                pre: pending.pre.clone(),
                post: None,
            });
        }
        self.skip(&pending.label, pending.weekly_resets_at);
        pending.paused = Some(why.to_owned());
        self.pending = Some(pending);
        Event::Paused {
            at,
            key,
            why: why.to_owned(),
        }
    }
    /// `reset off`: clears a halt and stops any pending redemption (see
    /// `abandon`). Returns whether anything changed, and the journal event.
    pub fn turn_off(&mut self, at: u64) -> (bool, Option<Event>) {
        let halted = self.halted.take().is_some();
        self.unverified_streak = 0;
        let event = match self.pending.take() {
            Some(p) if p.paused.is_none() => {
                Some(self.abandon(p, "usage resets were turned off", at))
            }
            other => {
                // Already paused: kept as it is.
                self.pending = other;
                None
            }
        };
        (halted || event.is_some(), event)
    }
    /// The log without idempotency keys or credit ids, for status output.
    pub fn summary(&self) -> Value {
        serde_json::json!({
            "pending": self.pending.as_ref().map(|p| serde_json::json!({
                "label": p.label,
                "attempts": p.attempts,
                "retry_at": p.retry_at,
                "started_at": p.started_at,
                "paused": p.paused,
            })),
            "halted": self.halted,
            "skipped": self.skipped,
            "history": self.history.iter().rev().take(10).collect::<Vec<_>>(),
        })
    }
}

const MONEY_PREFIXES: &[&str] = &[
    "purchas", "pay", "paid", "bill", "invoic", "upgrad", "buy", "bought", "charg", "pric", "cost",
    "subscri", "credit", "checkout", "money", "refund", "topup", "spend", "overage", "reserve",
];
const MONEY_WORDS: &[&str] = &["fee", "fees", "usd", "eur", "gbp", "card"];
const MONEY_PHRASES: &[&str] = &["extra usage", "add credit", "top up"];

/// Whether provider text mentions credits, purchases, payment, billing,
/// upgrades or extra usage. Errs on the side of refusing.
pub fn mentions_money(text: &str) -> bool {
    if text.chars().any(|c| matches!(c, '$' | '€' | '£' | '¥')) {
        return true;
    }
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let joined = words.join(" ");
    words.iter().any(|w| {
        MONEY_WORDS.contains(w) || MONEY_PREFIXES.iter().any(|prefix| w.starts_with(prefix))
    }) || MONEY_PHRASES.iter().any(|phrase| joined.contains(phrase))
}
fn credit_mentions_money(credit: &ResetCredit) -> bool {
    [&credit.title, &credit.description]
        .into_iter()
        .flatten()
        .any(|text| mentions_money(text))
}
/// Any string in a response, outside its `outcome` code, that mentions money.
fn response_mentions_money(v: &Value) -> bool {
    match v {
        Value::String(s) => mentions_money(s),
        Value::Array(items) => items.iter().any(response_mentions_money),
        Value::Object(map) => map
            .iter()
            .any(|(key, value)| key != "outcome" && response_mentions_money(value)),
        _ => false,
    }
}

/// Whether a reading shows an account signed out (its login rejected): such
/// an account can't use a reset, so it neither blocks one nor gets one.
fn signed_out(cache: &Cached) -> bool {
    matches!(
        cache.error.as_deref(),
        Some("http-401" | "refresh-invalid-grant" | "refresh-http-401")
    )
}

/// When the pool counts as exhausted, and when each account's quota comes
/// back. **This reading is the owner's policy decision** (audit F4): the
/// pool is exhausted when every *pool-usable* Codex account (not reserved,
/// not signed out; those neither block nor get chosen) is out of usage: the
/// backend denies ordinary usage, or its weekly window is used up and hasn't
/// reset. A used-up 5-hour window alone counts only with the explicit
/// `reset_session_windows` opt-in. Unknown usage on a usable account defers.
///
/// Returns, for each usable account (an index into `entries`), its recovery
/// boundary: the next time its quota would come back by itself, i.e. the
/// latest reset among its used-up windows. For an account out of weekly
/// usage that is the weekly reset, so 7 days outranks 3 days.
fn guard(
    entries: &[(Account, Cached)],
    settings: &Auto,
    at: u64,
) -> std::result::Result<Vec<(usize, u64)>, Hold> {
    let mut usable = Vec::new();
    for (index, (account, cache)) in entries.iter().enumerate() {
        if account.provider != Provider::Codex
            || !settings.allows(&account.label, None)
            || signed_out(cache)
        {
            continue;
        }
        let unknown = || Hold::UsageUnknown {
            label: account.label.clone(),
        };
        cache.used(at).ok_or_else(unknown)?;
        let future = |w: &&crate::usage::Window| w.resets_at.is_some_and(|r| r > at);
        // By default only a used-up weekly window counts; a used-up 5-hour
        // window counts too only with `reset_session_windows`.
        let counts = |w: &&crate::usage::Window| {
            settings.reset_session_windows
                || w.duration_minutes == Some(10080)
                || w.name == "weekly"
        };
        let used_up = cache
            .usage
            .windows
            .iter()
            .filter(future)
            .filter(counts)
            .filter(|w| w.used_percent >= 100.0)
            .filter_map(|w| w.resets_at)
            .max();
        let denied = cache.usage.ordinary_usage == crate::usage::OrdinaryUsage::Denied;
        let boundary = match (used_up, denied) {
            (Some(boundary), _) => boundary,
            // Denied with weekly room: under the weekly-only default that
            // is a hold, not a spend (the denial may be the 5-hour limit).
            (None, true) if !settings.reset_session_windows => {
                return Err(Hold::Headroom {
                    label: account.label.clone(),
                });
            }
            // Denied, with the session opt-in: back when its windows reset.
            (None, true) => cache
                .usage
                .windows
                .iter()
                .filter(future)
                .filter_map(|w| w.resets_at)
                .max()
                .ok_or_else(unknown)?,
            (None, false) => {
                return Err(Hold::Headroom {
                    label: account.label.clone(),
                });
            }
        };
        usable.push((index, boundary));
    }
    if usable.is_empty() {
        return Err(Hold::NoAccounts);
    }
    Ok(usable)
}

/// What an account's reading says about its reset credits.
enum Credit<'a> {
    Known(&'a ResetCredit),
    None,
    /// Only a count, no count, or a count the listed credits don't explain.
    Unknown,
}
fn credit_of(cache: &Cached, at: u64) -> std::result::Result<Credit<'_>, ()> {
    let Some(count) = cache.usage.available_usage_resets else {
        return Ok(Credit::Unknown);
    };
    if count == 0 {
        return Ok(Credit::None);
    }
    if !cache.usage.reset_credits_listed {
        return Ok(Credit::Unknown);
    }
    let credits: Vec<&ResetCredit> = cache
        .usage
        .reset_credits
        .iter()
        .filter(|c| c.available() && c.expires_at.is_none_or(|e| e > at))
        .collect();
    if credits.iter().any(|c| credit_mentions_money(c)) {
        return Err(());
    }
    let soonest = |c: &&ResetCredit| (c.expires_at.unwrap_or(u64::MAX), c.id.clone());
    Ok(credits
        .into_iter()
        .min_by(|a, b| soonest(a).cmp(&soonest(b)))
        .map_or(Credit::Unknown, Credit::Known))
}

/// The rule, without I/O: redeem nothing unless every Codex account is out of
/// weekly usage; then pick the unreserved account with an available,
/// money-free credit whose weekly window resets farthest away. Ties go to the
/// account whose credit expires soonest, then to the label. Unknown usage or
/// reset times mean no reset; one account's money-mentioning offer refuses
/// the whole decision.
pub fn decide(
    provider: Provider,
    settings: &Auto,
    entries: &[(Account, Cached)],
    log: &ResetLog,
    at: u64,
) -> std::result::Result<ResetDecision, Refusal> {
    if settings.auto_reset == AutoReset::Off {
        return Err(Hold::Off.into());
    }
    if provider != Provider::Codex {
        return Err(Hold::Unsupported.into());
    }
    if log.halted.is_some() {
        return Err(Hold::Halted.into());
    }
    if let Some(until) = log.cooldown_until().filter(|until| *until > at) {
        return Err(Hold::Cooldown { until }.into());
    }
    if let Some(v) = &log.verifying {
        return Err(Hold::Verifying {
            label: v.label.clone(),
        }
        .into());
    }
    let usable = guard(entries, settings, at)?;
    let accounts = usable.len();
    // (boundary, credit expiry, label, credit) of the best known candidate,
    // and the best boundary among accounts whose credits aren't known.
    let mut best: Option<(u64, u64, &str, &ResetCredit)> = None;
    let mut unknown: Option<(u64, &str)> = None;
    for (index, boundary) in usable {
        let (account, cache) = &entries[index];
        if log.skipped(&account.label, at) {
            continue;
        }
        let credit = match credit_of(cache, at) {
            Ok(Credit::Known(credit)) => credit,
            Ok(Credit::None) => continue,
            Ok(Credit::Unknown) => {
                if unknown.is_none_or(|(b, _)| boundary > b) {
                    unknown = Some((boundary, account.label.as_str()));
                }
                continue;
            }
            Err(()) => {
                return Err(Refusal::Money {
                    label: account.label.clone(),
                });
            }
        };
        let expires = credit.expires_at.unwrap_or(u64::MAX);
        let better = best.is_none_or(|(w, e, label, _)| {
            (std::cmp::Reverse(boundary), expires, account.label.as_str())
                < (std::cmp::Reverse(w), e, label)
        });
        if better {
            best = Some((boundary, expires, account.label.as_str(), credit));
        }
    }
    // An account whose credits aren't known could be the right one: defer
    // rather than spend on a nearer one (never consume to find out).
    if let Some((boundary, label)) = unknown
        && best.is_none_or(|(b, _, _, _)| boundary >= b)
    {
        return Err(Hold::AvailabilityUnknown {
            label: label.to_owned(),
        }
        .into());
    }
    let (weekly, _, label, credit) = best.ok_or(Hold::NoCredit)?;
    Ok(ResetDecision {
        label: label.to_owned(),
        credit_id: credit.id.clone(),
        weekly_resets_at: weekly,
        credit_expires_at: credit.expires_at,
        reason: format!(
            "all {accounts} usable Codex accounts are out of usage; {label}'s quota comes back farthest away, in {}",
            crate::display::duration(weekly.saturating_sub(at))
        ),
    })
}

/// Why `decide` returned no decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    Hold(Hold),
    /// An available credit's text mentions money.
    Money {
        label: String,
    },
}
impl From<Hold> for Refusal {
    fn from(hold: Hold) -> Self {
        Self::Hold(hold)
    }
}

/// The I/O a reset step needs.
pub trait Port {
    /// Reads one account's usage the normal way (`usage::cached_for_reset`):
    /// the cache while it's due for no poll, honouring a failure's backoff
    /// and Retry-After; never a forced read.
    fn refresh(&mut self, account: &Account) -> Result<Cached>;
    /// The same, except that a reading from before `since` (when a reset was
    /// redeemed, or a redeem request sent) is due now.
    fn refresh_since(&mut self, account: &Account, _since: u64) -> Result<Cached> {
        self.refresh(account)
    }
    /// A re-read within one step, `after` seconds after the last read: the
    /// same as [`Port::refresh_since`], except that a reading at least
    /// `after` seconds old is due now too. A failure's backoff and a
    /// Retry-After still hold.
    fn reread(&mut self, account: &Account, since: u64, _after: u64) -> Result<Cached> {
        self.refresh_since(account, since)
    }
    /// Sends `account/rateLimitResetCredit/consume` and returns its result.
    fn redeem(
        &mut self,
        account: &Account,
        idempotency_key: &str,
        credit_id: &str,
    ) -> Result<Value>;
    fn save(&mut self, log: &ResetLog) -> Result<()>;
    fn new_key(&mut self) -> Result<String>;
    /// Appends one journal event durably (fsynced) before going on.
    fn journal(&mut self, event: &Event) -> Result<()>;
    /// The reset mode as stored now, rechecked right before a request is sent.
    fn mode(&mut self) -> Result<AutoReset>;
    /// Waits before re-reading an account after a redemption.
    fn pause(&mut self, secs: u64) {
        std::thread::sleep(std::time::Duration::from_secs(secs));
    }
    /// The time now, after a redeem request returned.
    fn now(&mut self) -> u64 {
        crate::now()
    }
    /// Waits until the clock is past `second`, so a reading taken next is
    /// stamped later than it.
    ///
    /// Bounded by [`WAIT_PAST_CAP`]: a wall clock stepped back during the
    /// request can't hold the reset lock for long. A reading taken too soon
    /// then just doesn't count as after the redemption; later ticks re-read.
    fn wait_past(&mut self, second: u64) {
        wait_until_past(crate::now, second, WAIT_PAST_CAP);
    }
}

/// The longest [`Port::wait_past`] waits for the wall clock.
const WAIT_PAST_CAP: Duration = Duration::from_secs(3);

/// Polls `now` until it is past `second`, or `cap` (monotonic) has passed.
fn wait_until_past(mut now: impl FnMut() -> u64, second: u64, cap: Duration) {
    let deadline = std::time::Instant::now() + cap;
    while now() <= second && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The confirming read right before a spend is fresh: a reading older than
/// this (seconds) is read again, still honouring a failure's backoff and a
/// Retry-After.
const PRE_SPEND_MAX_AGE: u64 = 10;

/// Re-reads within one tick after a redemption, before handing over to
/// later ticks: delays (seconds) before the second and third reads.
const VERIFY_PAUSES: [u64; 2] = [2, 5];
/// Later ticks re-read at most this often, doubling up to the cap.
const VERIFY_BACKOFF: u64 = 15;
const VERIFY_BACKOFF_CAP: u64 = 300;
/// Re-read ticks before giving up (about half an hour).
const VERIFY_TRIES: u32 = 8;

/// Reads `label` until it shows usable quota, then journals Recovered so
/// waiting supervisors wake on a fresh reading. Returns the last reading.
///
/// Until it does, its account is skipped until `until` (its weekly window
/// end): a reset that didn't restore quota is never followed by another on
/// that account, whatever the cooldown. A verification that ends without a
/// usable reading (Unverified) counts toward [`UNVERIFIED_HALT`].
#[allow(clippy::too_many_arguments)]
fn verify(
    port: &mut impl Port,
    log: &mut ResetLog,
    account: &Account,
    key: &str,
    until: u64,
    since: u64,
    at: u64,
    pauses: &[u64],
) -> Result<Option<Cached>> {
    let mut last = None;
    for n in 0..=pauses.len() {
        let read = if n == 0 {
            port.refresh_since(account, since)
        } else {
            port.pause(pauses[n - 1]);
            port.reread(account, since, pauses[n - 1])
        };
        if let Ok(fresh) = read {
            let usable = fresh
                .used(fresh.fetched_at.max(at))
                .is_some_and(|u| u < 100.0);
            last = Some(fresh);
            if usable {
                port.journal(&Event::Recovered {
                    at,
                    key: key.to_owned(),
                    label: account.label.clone(),
                })?;
                log.verifying = None;
                log.unverified_streak = 0;
                log.skipped
                    .retain(|s| !(s.label == account.label && s.until == until));
                return Ok(last);
            }
        }
    }
    log.skip(&account.label, until);
    let tries = log.verifying.as_ref().map_or(0, |v| v.tries) + 1;
    let delay = (VERIFY_BACKOFF << (tries - 1).min(5)).min(VERIFY_BACKOFF_CAP);
    if tries > VERIFY_TRIES || at >= until {
        port.journal(&Event::Unverified {
            at,
            key: key.to_owned(),
            why: if at >= until {
                "its weekly window ended".into()
            } else {
                format!("no usable reading after {VERIFY_TRIES} re-reads")
            },
        })?;
        log.verifying = None;
        log.unverified_streak += 1;
        if log.unverified_streak >= UNVERIFIED_HALT && log.halted.is_none() {
            let why = format!(
                "{} redeemed resets in a row never restored usable quota",
                log.unverified_streak
            );
            port.journal(&Event::Halted {
                at,
                why: why.clone(),
            })?;
            log.halted = Some(why);
        }
        return Ok(last);
    }
    log.verifying = Some(Verifying {
        label: account.label.clone(),
        key: key.to_owned(),
        next_at: at.saturating_add(delay),
        tries,
        until,
        since,
    });
    Ok(last)
}

/// What one step did.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "step", rename_all = "kebab-case")]
pub enum Step {
    Held {
        hold: Hold,
    },
    /// Dry-run: what `on` would do. `logged` is false when the same decision
    /// was already logged.
    WouldReset {
        decision: ResetDecision,
        logged: bool,
    },
    Reset {
        decision: ResetDecision,
        outcome: String,
        available_resets: Option<u64>,
    },
    /// Codex declined (nothing to reset, or no credit); not retried this window.
    Declined {
        label: String,
        outcome: String,
    },
    Failed {
        label: String,
        attempts: u32,
        retry_at: Option<u64>,
    },
    /// A redemption is waiting to be retried with its original key.
    Waiting {
        label: String,
        retry_at: u64,
    },
    /// A redemption that may have spent a credit is kept, paused, until
    /// `reset retry` or `reset dismiss`; nothing new is decided meanwhile.
    Paused {
        label: String,
        why: String,
    },
    /// A credit or response mentioned money.
    Refused {
        label: String,
        halted: bool,
    },
}
impl Step {
    /// One log line, or nothing for a quiet step. Never includes keys or ids.
    pub fn message(&self, at: u64) -> Option<String> {
        let dur = |t: u64| crate::display::duration(t.saturating_sub(at));
        Some(match self {
            Self::Held { .. } | Self::Waiting { .. } => return None,
            Self::WouldReset { logged: false, .. } => return None,
            Self::WouldReset { decision, .. } => format!(
                "aswap: dry-run: would reset codex:{} (weekly resets in {}; all Codex accounts exhausted)",
                decision.label,
                dur(decision.weekly_resets_at)
            ),
            Self::Reset {
                decision,
                available_resets,
                ..
            } => format!(
                "aswap: reset codex:{} usage with one reset credit (weekly was due in {}; all Codex accounts exhausted); {} left",
                decision.label,
                dur(decision.weekly_resets_at),
                available_resets.map_or("unknown".into(), |n| n.to_string())
            ),
            Self::Declined { label, outcome } => format!(
                "aswap: Codex declined the codex:{label} usage reset ({outcome}); not retrying before its weekly reset"
            ),
            Self::Failed {
                label,
                attempts,
                retry_at: Some(retry_at),
            } => format!(
                "aswap: codex:{label} usage reset failed (attempt {attempts}/{MAX_ATTEMPTS}); retrying in {}",
                dur(*retry_at)
            ),
            Self::Failed { label, .. } => format!(
                "aswap: codex:{label} usage reset failed {MAX_ATTEMPTS} times; giving up until its weekly reset"
            ),
            Self::Paused { label, why } => format!(
                "aswap: codex:{label} usage reset paused with its outcome unknown ({why}); its key is kept: `aswap auto codex reset retry` resends it, `reset dismiss` drops it"
            ),
            Self::Refused { label, halted } => format!(
                "aswap: refused to reset codex:{label}: the reset offer mentions payment, credits or upgrades{}",
                if *halted {
                    "; usage resets halted until `aswap auto codex reset off`"
                } else {
                    ""
                }
            ),
        })
    }
}

/// Runs one reset decision. Dry-run never redeems; `on` redeems at most one
/// credit per step, persisting the idempotency key before the request.
pub fn step(
    port: &mut impl Port,
    provider: Provider,
    settings: &Auto,
    mut entries: Vec<(Account, Cached)>,
    log: &mut ResetLog,
    follower: bool,
    at: u64,
) -> Result<Step> {
    let held = |hold| Ok(Step::Held { hold });
    if settings.auto_reset == AutoReset::Off {
        return held(Hold::Off);
    }
    if provider != Provider::Codex {
        return held(Hold::Unsupported);
    }
    if follower {
        return held(Hold::Follower);
    }
    log.prune(at);
    if let Some(v) = log.verifying.clone()
        && at >= v.next_at
    {
        if let Some((account, _)) = entries.iter().find(|(a, _)| a.label == v.label) {
            let account = account.clone();
            verify(port, log, &account, &v.key, v.until, v.since, at, &[])?;
        } else {
            // Its account is gone: end it for good, or load would rebuild it.
            port.journal(&Event::Unverified {
                at,
                key: v.key.clone(),
                why: ACCOUNT_REMOVED.into(),
            })?;
            log.verifying = None;
        }
        port.save(log)?;
    }
    if let Some(pending) = log.pending.clone() {
        return resume(port, settings, &entries, log, pending, at);
    }
    // A usable account without a fresh reading (one a run just marked
    // limited, say) is read now, so it's known rather than deferring.
    for (account, cache) in &mut entries {
        if account.provider == Provider::Codex
            && settings.allows(&account.label, None)
            && !signed_out(cache)
            && cache.used(at).is_none()
            && let Ok(fresh) = port.refresh(account)
        {
            *cache = fresh;
        }
    }
    let decision = match decide(provider, settings, &entries, log, at) {
        Ok(decision) => decision,
        Err(Refusal::Hold(hold)) => return held(hold),
        Err(Refusal::Money { label }) => return refuse(port, settings, log, label, None, at),
    };
    if settings.auto_reset == AutoReset::DryRun {
        let mark = DryRunMark {
            label: decision.label.clone(),
            weekly_resets_at: decision.weekly_resets_at,
        };
        let logged = log.last_dry_run.as_ref() != Some(&mark);
        if logged {
            log.last_dry_run = Some(mark);
            log.push(Record {
                at,
                label: decision.label.clone(),
                outcome: "dry-run".into(),
                weekly_resets_at: Some(decision.weekly_resets_at),
                reason: decision.reason.clone(),
                pre: entries
                    .iter()
                    .find(|(a, _)| a.label == decision.label)
                    .map(|(_, c)| Snapshot::of(c)),
                post: None,
            });
            port.save(log)?;
        }
        return Ok(Step::WouldReset { decision, logged });
    }
    // On: confirm with a fresh read of the chosen account before spending.
    // The candidate scan used the ordinary cached read; this one may not.
    let Some(index) = entries.iter().position(|(a, _)| a.label == decision.label) else {
        return held(Hold::Changed {
            label: decision.label,
        });
    };
    let account = entries[index].0.clone();
    // A reading older than that (the usage lock timed out and handed back
    // the cached one) never decides a spend.
    let fresh_since = at.saturating_sub(PRE_SPEND_MAX_AGE);
    let Some(pre) = port
        .refresh_since(&account, fresh_since)
        .ok()
        .filter(|pre| pre.fetched_at >= fresh_since)
    else {
        return held(Hold::UsageUnknown {
            label: account.label,
        });
    };
    entries[index].1 = pre.clone();
    let decision = match decide(provider, settings, &entries, log, at) {
        Ok(fresh) if fresh.label == decision.label => fresh,
        Ok(_) => {
            return held(Hold::Changed {
                label: decision.label,
            });
        }
        Err(Refusal::Hold(hold)) => return held(hold),
        Err(Refusal::Money { label }) => return refuse(port, settings, log, label, None, at),
    };
    log.pending = Some(Pending {
        label: decision.label.clone(),
        credit_id: decision.credit_id.clone(),
        idempotency_key: port.new_key()?,
        weekly_resets_at: decision.weekly_resets_at,
        reason: decision.reason.clone(),
        started_at: at,
        attempts: 0,
        retry_at: at,
        pre: Some(Snapshot::of(&pre)),
        paused: None,
        reconcile: false,
        last_attempt_at: None,
    });
    // The intent is journaled (fsynced) before anything is sent.
    port.journal(&Event::Intent {
        at,
        pending: log.pending.clone().expect("just set"),
    })?;
    port.save(log)?;
    attempt(port, settings, log, &account, at)
}

/// A pending redemption retries with its original key, so it can never spend
/// a second credit. Before each retry it is checked like a fresh decision: the
/// account is read again, must still exist, be unreserved and out of weekly
/// usage, and its credit must not have expired or mention money. If any
/// Codex account has room again the earlier request may have worked. A
/// pending whose window passed, whose account is gone, or that can no longer
/// be sent is dropped and recorded, never left waiting forever.
fn resume(
    port: &mut impl Port,
    settings: &Auto,
    entries: &[(Account, Cached)],
    log: &mut ResetLog,
    pending: Pending,
    at: u64,
) -> Result<Step> {
    if pending.paused.is_some() {
        return Ok(Step::Held {
            hold: Hold::Unresolved {
                label: pending.label,
            },
        });
    }
    // `reset retry`: finish the attempted redemption with its own key. This
    // is reconciliation, not a new spend decision, so the new-spend checks
    // don't apply; only the mode, a halt and the account's presence do.
    if pending.reconcile {
        if settings.auto_reset != AutoReset::On || log.halted.is_some() {
            return Ok(Step::Waiting {
                label: pending.label.clone(),
                retry_at: pending.retry_at,
            });
        }
        let Some((account, _)) = entries.iter().find(|(a, _)| a.label == pending.label) else {
            return drop_pending(port, log, pending, "its account was removed", at);
        };
        let account = account.clone();
        // Usable quota again after the unanswered send: it evidently worked
        // (a lost reply). Take it as redeemed and send nothing more.
        // Without a fresh, usable reading of the target, nothing is sent: a
        // resend can be a first spend if the earlier attempt never arrived.
        let fresh = match port.refresh_since(&account, pending.started_at) {
            Ok(fresh) if fresh.used(at).is_some() => fresh,
            _ => return repause(port, log, pending, "its usage is unknown", at),
        };
        if fresh.used(at).is_some_and(|used| used < 100.0) {
            // Stamped when the last attempt was sent, which is when the
            // credit was spent at the latest; this tick only noticed it.
            let spent = pending.last_attempt_at.map_or(at, |sent| sent.min(at));
            port.journal(&Event::Outcome {
                at: spent,
                key: pending.idempotency_key.clone(),
                outcome: "reconciled".into(),
            })?;
            log.pending = None;
            log.push(Record {
                at: spent,
                label: pending.label.clone(),
                outcome: "reconciled".into(),
                weekly_resets_at: Some(pending.weekly_resets_at),
                reason: "an unanswered redeem request: the account has usable quota again, so it is taken as redeemed; nothing resent".into(),
                pre: pending.pre.clone(),
                post: Some(Snapshot::of(&fresh)),
            });
            port.save(log)?;
            let decision = ResetDecision {
                label: pending.label.clone(),
                credit_id: pending.credit_id.clone(),
                weekly_resets_at: pending.weekly_resets_at,
                credit_expires_at: None,
                reason: pending.reason.clone(),
            };
            return Ok(Step::Reset {
                decision,
                outcome: "reconciled".into(),
                available_resets: fresh.usage.available_usage_resets,
            });
        }
        // Still out of usage. The resend must pass the same checks as a new
        // spend: the pool still exhausted (under the weekly rule) and the
        // target freshly known; otherwise it stays paused, key kept.
        let mut entries = entries.to_vec();
        if let Some(entry) = entries.iter_mut().find(|(a, _)| a.label == pending.label) {
            entry.1 = fresh;
        }
        match guard(&entries, settings, at) {
            Ok(usable)
                if usable
                    .iter()
                    .any(|(i, _)| entries[*i].0.label == pending.label) =>
            {
                // A same-key resend may be a first spend: the credit's own checks
                // apply too (money wording halts, an expired credit waits).
                if let Some(credit) = entries
                    .iter()
                    .find(|(a, _)| a.label == pending.label)
                    .and_then(|(_, c)| {
                        c.usage
                            .reset_credits
                            .iter()
                            .find(|c| c.id == pending.credit_id)
                    })
                {
                    if credit_mentions_money(credit) {
                        let label = pending.label.clone();
                        let event = log.abandon(pending, "its credit now mentions money", at);
                        port.journal(&event)?;
                        return refuse(port, settings, log, label, None, at);
                    }
                    if credit.expires_at.is_some_and(|e| e <= at) {
                        return repause(port, log, pending, "its credit has expired", at);
                    }
                }
                return attempt(port, settings, log, &account, at);
            }
            Err(Hold::UsageUnknown { .. }) => {
                return repause(port, log, pending, "another account's usage is unknown", at);
            }
            _ => return repause(port, log, pending, "unresolved, quota recovered", at),
        }
    }
    let waiting = Step::Waiting {
        label: pending.label.clone(),
        retry_at: pending.retry_at,
    };
    let Some(index) = entries.iter().position(|(a, _)| a.label == pending.label) else {
        return drop_pending(port, log, pending, "its account was removed", at);
    };
    if at >= pending.weekly_resets_at {
        return drop_pending(port, log, pending, "its weekly window has passed", at);
    }
    if !settings.allows(&pending.label, None) {
        return drop_pending(port, log, pending, "its account is reserved", at);
    }
    if !matches!(
        guard(entries, settings, at),
        Ok(_) | Err(Hold::UsageUnknown { .. })
    ) {
        return drop_pending(port, log, pending, "an account has usable quota again", at);
    }
    if settings.auto_reset != AutoReset::On || at < pending.retry_at || log.halted.is_some() {
        return Ok(waiting);
    }
    let account = entries[index].0.clone();
    let Ok(fresh) = port.refresh_since(&account, pending.started_at) else {
        return Ok(waiting);
    };
    let mut entries = entries.to_vec();
    entries[index].1 = fresh;
    match guard(&entries, settings, at) {
        Ok(_) => {}
        Err(Hold::UsageUnknown { .. }) => return Ok(waiting),
        Err(_) => {
            return drop_pending(port, log, pending, "an account has usable quota again", at);
        }
    }
    // The credit is sent by id, so only that credit can be spent. A credit
    // no longer listed may be the one this key already redeemed: retry.
    if let Some(credit) = entries[index]
        .1
        .usage
        .reset_credits
        .iter()
        .find(|c| c.id == pending.credit_id)
    {
        if credit_mentions_money(credit) {
            let label = pending.label.clone();
            let event = log.abandon(pending, "its credit now mentions money", at);
            port.journal(&event)?;
            return refuse(port, settings, log, label, None, at);
        }
        if credit.expires_at.is_some_and(|e| e <= at) {
            return drop_pending(port, log, pending, "its credit has expired", at);
        }
    }
    attempt(port, settings, log, &account, at)
}

/// A `reset retry` that may not send now: paused again, key kept, until the
/// next `reset retry` or `reset dismiss`.
fn repause(
    port: &mut impl Port,
    log: &mut ResetLog,
    mut pending: Pending,
    why: &str,
    at: u64,
) -> Result<Step> {
    pending.reconcile = false;
    let label = pending.label.clone();
    let event = log.abandon(pending, why, at);
    port.journal(&event)?;
    port.save(log)?;
    Ok(Step::Paused {
        label,
        why: why.to_owned(),
    })
}

/// Drops a pending redemption and records why. One that was sent may have
/// spent its credit: it is recorded as unconfirmed, which starts the
/// cooldown, and its account is skipped until that weekly window passes.
fn drop_pending(
    port: &mut impl Port,
    log: &mut ResetLog,
    pending: Pending,
    why: &str,
    at: u64,
) -> Result<Step> {
    let label = pending.label.clone();
    let event = log.abandon(pending, why, at);
    port.journal(&event)?;
    port.save(log)?;
    Ok(match event {
        Event::Paused { why, .. } => Step::Paused { label, why },
        _ => Step::Held {
            hold: Hold::Changed { label },
        },
    })
}

enum Outcome {
    Reset(&'static str),
    Declined(&'static str),
    Money,
    Unknown,
}
fn classify(v: &Value) -> Outcome {
    if response_mentions_money(v) {
        return Outcome::Money;
    }
    match v.get("outcome").and_then(Value::as_str) {
        Some("reset") => Outcome::Reset("reset"),
        Some("alreadyRedeemed") => Outcome::Reset("already-redeemed"),
        Some("nothingToReset") => Outcome::Declined("nothing-to-reset"),
        Some("noCredit") => Outcome::Declined("no-credit"),
        _ => Outcome::Unknown,
    }
}

/// Sends the pending redemption once. The attempt is counted and saved first.
fn attempt(
    port: &mut impl Port,
    settings: &Auto,
    log: &mut ResetLog,
    account: &Account,
    at: u64,
) -> Result<Step> {
    let mut pending = log.pending.clone().ok_or(Error("no pending reset"))?;
    // Recheck the authority to send at the last moment: a `reset off` or
    // `dry-run` stored since the tick began wins (it also takes the reset
    // lock, so it can't land between this check and the send).
    if port.mode()? != AutoReset::On {
        return Ok(Step::Waiting {
            label: pending.label,
            retry_at: pending.retry_at,
        });
    }
    pending.attempts += 1;
    pending.last_attempt_at = Some(at);
    port.journal(&Event::Attempt {
        at,
        key: pending.idempotency_key.clone(),
        n: pending.attempts,
    })?;
    log.pending = Some(pending.clone());
    port.save(log)?;
    let result = port.redeem(account, &pending.idempotency_key, &pending.credit_id);
    // The redemption is stamped when its request returned, not when the
    // tick began: a reading taken earlier in this tick, before the spend,
    // never counts as one taken after it.
    let done = port.now().max(at);
    let outcome_of = |outcome: &str| Event::Outcome {
        at: done,
        key: pending.idempotency_key.clone(),
        outcome: outcome.to_owned(),
    };
    let decision = ResetDecision {
        label: pending.label.clone(),
        credit_id: pending.credit_id.clone(),
        weekly_resets_at: pending.weekly_resets_at,
        credit_expires_at: None,
        reason: pending.reason.clone(),
    };
    let mut record = Record {
        at: done,
        label: pending.label.clone(),
        outcome: String::new(),
        weekly_resets_at: Some(pending.weekly_resets_at),
        reason: pending.reason.clone(),
        pre: pending.pre.clone(),
        post: None,
    };
    match result.as_ref().map(classify).unwrap_or(Outcome::Unknown) {
        Outcome::Money => {
            // The halt first: a crash after it can't forget the refusal.
            let why = format!("codex:{} reset response mentioned money", pending.label);
            port.journal(&Event::Halted {
                at,
                why: why.clone(),
            })?;
            log.halted = Some(why);
            port.journal(&outcome_of("refused-response"))?;
            log.pending = None;
            let label = pending.label.clone();
            refuse(port, settings, log, label, Some(record), at)
        }
        Outcome::Reset(outcome) => {
            port.journal(&outcome_of(outcome))?;
            log.pending = None;
            // Readings count as after the redemption only from the next
            // second on (`runner`'s hold release compares strictly).
            port.wait_past(done);
            let post = verify(
                port,
                log,
                account,
                &pending.idempotency_key,
                pending.weekly_resets_at,
                done,
                at,
                &VERIFY_PAUSES,
            )?;
            let available_resets = post.as_ref().and_then(|c| c.usage.available_usage_resets);
            record.outcome = outcome.into();
            record.post = post.as_ref().map(Snapshot::of);
            log.push(record);
            port.save(log)?;
            Ok(Step::Reset {
                decision,
                outcome: outcome.into(),
                available_resets,
            })
        }
        Outcome::Declined(outcome) => {
            port.journal(&outcome_of(outcome))?;
            log.pending = None;
            record.outcome = outcome.into();
            log.push(record);
            log.skip(&pending.label, pending.weekly_resets_at);
            port.save(log)?;
            Ok(Step::Declined {
                label: pending.label,
                outcome: outcome.into(),
            })
        }
        Outcome::Unknown if pending.attempts >= MAX_ATTEMPTS => {
            // Out of attempts with no answer: pause, never forget the key.
            let why = format!("no answer after {MAX_ATTEMPTS} attempts");
            let label = pending.label.clone();
            let event = log.abandon(pending, &why, at);
            port.journal(&event)?;
            port.save(log)?;
            Ok(Step::Paused { label, why })
        }
        Outcome::Unknown => {
            let retry_at = at.saturating_add(RETRY_BASE << (pending.attempts - 1).min(8));
            if let Some(p) = log.pending.as_mut() {
                p.retry_at = retry_at;
            }
            record.outcome = "failed".into();
            log.push(record);
            port.save(log)?;
            Ok(Step::Failed {
                label: pending.label,
                attempts: pending.attempts,
                retry_at: Some(retry_at),
            })
        }
    }
}

/// Money wording: in `on`, halt until `reset off`; in dry-run, only report.
/// `response` is the attempt's record when a redeem response mentioned money.
fn refuse(
    port: &mut impl Port,
    settings: &Auto,
    log: &mut ResetLog,
    label: String,
    response: Option<Record>,
    at: u64,
) -> Result<Step> {
    let halted = settings.auto_reset == AutoReset::On;
    let repeated = log
        .history
        .last()
        .is_some_and(|r| r.outcome == "refused" && r.label == label);
    if halted || !repeated || response.is_some() {
        let outcome = if response.is_some() {
            "refused-response"
        } else {
            "refused"
        };
        let mut record = response.unwrap_or(Record {
            at,
            label: label.clone(),
            outcome: String::new(),
            weekly_resets_at: None,
            reason: String::new(),
            pre: None,
            post: None,
        });
        record.outcome = outcome.into();
        record.reason = "the reset offer mentions payment, credits or upgrades".into();
        log.push(record);
        if halted {
            let why = match &log.halted {
                Some(why) => why.clone(),
                None => format!("codex:{label} reset offer mentioned money"),
            };
            if log.halted.is_none() {
                port.journal(&Event::Halted {
                    at,
                    why: why.clone(),
                })?;
            }
            log.halted = Some(why);
        }
        port.save(log)?;
    }
    Ok(Step::Refused { label, halted })
}

/// When a pending post-reset re-read is due, if any (Codex only).
pub fn verify_due(store: &Store, provider: Provider) -> Option<u64> {
    if provider != Provider::Codex {
        return None;
    }
    // Only when a tick would run it: not with resets off, nor on a follower.
    if crate::coordination::follower(store).ok()? {
        return None;
    }
    let _lock = store.lock().ok()?;
    let mode = store
        .load()
        .ok()?
        .auto
        .get(&provider)
        .map(|a| a.auto_reset)
        .unwrap_or_default();
    if mode == AutoReset::Off {
        return None;
    }
    load(store).ok()?.verifying.map(|v| v.next_at)
}

/// Seconds the monitor sleeps before its next tick: its usual interval, or
/// less when a post-reset re-read is due sooner.
pub fn monitor_wait(store: &Store, provider: Provider, at: u64) -> u64 {
    let interval = store.poll_interval_seconds();
    crate::hot_update::policy::Decision::Monitor {
        interval,
        verify_in: verify_due(store, provider).map(|due| due.saturating_sub(at)),
    }
    .decide()
}

pub fn log_path(store: &Store) -> PathBuf {
    store.root.join("codex-resets.json")
}
/// When each account last had a usage-limit reset redeemed (outcome
/// `reset` or `already-redeemed`), from the reset log. Read without the store
/// lock: the log is written atomically.
pub fn redeemed(store: &Store) -> std::collections::BTreeMap<String, u64> {
    let mut last = std::collections::BTreeMap::new();
    // Through load(): the journal may hold an outcome the snapshot missed.
    if let Ok(log) = load(store) {
        for record in log.history {
            if matches!(
                record.outcome.as_str(),
                "reset" | "already-redeemed" | "reconciled"
            ) {
                let at = last.entry(record.label).or_insert(0);
                *at = (*at).max(record.at);
            }
        }
    }
    last
}
/// Caller holds the store lock.
pub fn load(store: &Store) -> Result<ResetLog> {
    let path = log_path(store);
    let mut log: ResetLog = if path.exists() {
        store::json_read(&path)?
    } else {
        ResetLog::default()
    };
    // The journal is the authority on what is unresolved: the snapshot may
    // be older (a crash between the two writes) or lost.
    let journal = journal_path(store);
    if journal.exists() {
        let text = String::from_utf8(store::read_private(&journal)?)
            .safe("the reset journal is not UTF-8")?;
        let (open, closed) = replay(&text);
        // Endings the snapshot missed (a crash between the journal write and
        // the snapshot save, or a lost or older snapshot) are rebuilt from
        // the journal, so their cooldown, skip and "redeemed" signal hold. An
        // ending already recorded (same account, time and outcome) or older
        // than the snapshot's latest record is left alone, unless it ends
        // the redemption the snapshot still shows pending: the snapshot
        // never saw it, however it is stamped (a reconciled lost reply is
        // stamped at its attempt, before the records written since).
        let newest = log.history.iter().map(|r| r.at).max();
        let unseen = log.pending.as_ref().map(|p| p.idempotency_key.clone());
        let mut endings: Vec<(u64, Pending, String)> = closed
            .iter()
            .filter(|(key, (_, end))| {
                let at = match end {
                    Event::Outcome { at, .. }
                    | Event::Dropped { at, .. }
                    | Event::Dismissed { at, .. } => *at,
                    _ => 0,
                };
                newest.is_none_or(|newest| at >= newest) || unseen.as_ref() == Some(*key)
            })
            .map(|(_, (intent, end))| {
                let (at, outcome) = match end {
                    Event::Outcome { at, outcome, .. } => (*at, outcome.clone()),
                    Event::Dropped { at, .. } => (*at, "abandoned".into()),
                    Event::Dismissed { at, .. } => (*at, "dismissed".into()),
                    _ => (0, "unconfirmed".into()),
                };
                (at, intent.clone(), outcome)
            })
            .filter(|(at, intent, outcome)| {
                !log.history
                    .iter()
                    .any(|r| r.at == *at && r.label == intent.label && r.outcome == *outcome)
            })
            .collect();
        endings.sort_by_key(|(at, _, _)| *at);
        for (at, intent, outcome) in endings {
            if matches!(outcome.as_str(), "nothing-to-reset" | "no-credit") {
                log.skip(&intent.label, intent.weekly_resets_at);
            }
            log.push(Record {
                at,
                label: intent.label.clone(),
                outcome,
                weekly_resets_at: Some(intent.weekly_resets_at),
                reason: "rebuilt from the reset journal after an interrupted save".into(),
                pre: None,
                post: None,
            });
        }
        // A redemption whose Recovered never came (a crash after its outcome,
        // before a usable post-reset read) is verified again; a Recovered
        // that a lost save missed ends the verification.
        let recovered: std::collections::BTreeSet<String> = text
            .lines()
            .filter_map(|line| serde_json::from_str::<Event>(line).ok())
            .filter_map(|e| match e {
                Event::Recovered { key, .. } | Event::Unverified { key, .. } => Some(key),
                _ => None,
            })
            .collect();
        if log
            .verifying
            .as_ref()
            .is_some_and(|v| recovered.contains(&v.key))
        {
            log.verifying = None;
        }
        if log.verifying.is_none()
            && let Some((key, intent, redeemed_at)) = closed
                .iter()
                .filter_map(|(key, (intent, end))| match end {
                    Event::Outcome { at, outcome, .. }
                        if matches!(
                            outcome.as_str(),
                            "reset" | "already-redeemed" | "reconciled"
                        ) =>
                    {
                        Some((*at, key, intent))
                    }
                    _ => None,
                })
                .max_by_key(|(at, _, _)| *at)
                .map(|(at, key, intent)| (key.clone(), intent.clone(), at))
            && !recovered.contains(&key)
            && crate::now() < intent.weekly_resets_at
        {
            log.skip(&intent.label, intent.weekly_resets_at);
            log.verifying = Some(Verifying {
                label: intent.label.clone(),
                key,
                next_at: 0,
                tries: 0,
                until: intent.weekly_resets_at,
                since: redeemed_at,
            });
        }
        // A reset that ended Unverified skips its account until that weekly
        // window ends, and resets in a row that did count toward the halt
        // (cleared by a Recovered or by `reset off`), whatever the snapshot
        // kept.
        let mut streak = 0;
        for event in text
            .lines()
            .filter_map(|line| serde_json::from_str::<Event>(line).ok())
        {
            match event {
                Event::Unverified { key, why, .. } if why != ACCOUNT_REMOVED => {
                    if let Some((intent, _)) = closed.get(&key) {
                        streak += 1;
                        if crate::now() < intent.weekly_resets_at {
                            log.skip(&intent.label, intent.weekly_resets_at);
                        }
                    }
                }
                Event::Recovered { key, .. } => {
                    streak = 0;
                    if let Some((intent, _)) = closed.get(&key) {
                        log.skipped.retain(|s| {
                            !(s.label == intent.label && s.until == intent.weekly_resets_at)
                        });
                    }
                }
                Event::Unhalted { .. } => streak = 0,
                _ => {}
            }
        }
        log.unverified_streak = streak;
        // The journal's last halt event decides: a halt survives a lost
        // save, and `reset off` (Unhalted) clears it.
        let halt = text
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<Event>(line).ok())
            .find(|e| matches!(e, Event::Halted { .. } | Event::Unhalted { .. }));
        match halt {
            Some(Event::Halted { why, .. }) if log.halted.is_none() => log.halted = Some(why),
            Some(Event::Unhalted { .. }) => log.halted = None,
            _ => {}
        }
        // A snapshot pending the journal shows ended is over.
        if log
            .pending
            .as_ref()
            .is_some_and(|p| closed.contains_key(&p.idempotency_key))
            && open.as_ref().is_none_or(|o| {
                Some(&o.idempotency_key) != log.pending.as_ref().map(|p| &p.idempotency_key)
            })
        {
            log.pending = None;
        }
        match (&mut log.pending, open) {
            (Some(pending), Some(open)) if pending.idempotency_key == open.idempotency_key => {
                // The journal is the authority: a durable Resumed undoes a
                // pause the snapshot still shows, and vice versa.
                pending.attempts = pending.attempts.max(open.attempts);
                pending.last_attempt_at = pending.last_attempt_at.max(open.last_attempt_at);
                pending.paused = open.paused;
                pending.reconcile = open.reconcile;
            }
            // The journal holds a newer, unresolved redemption.
            (slot, Some(open)) => *slot = Some(open),
            // Nothing in the journal about it (an older log): keep it.
            _ => {}
        }
    }
    Ok(log)
}
pub fn journal_path(store: &Store) -> PathBuf {
    store.root.join("codex-resets.journal")
}
/// Appends one event to the journal and fsyncs it (and the directory when the
/// journal is new). Caller holds the reset lock.
pub fn append(store: &Store, event: &Event) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = journal_path(store);
    store::no_links(&path)?;
    let new = !path.exists();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .safe("cannot open the reset journal")?;
    // A torn last write (no final newline) must not swallow this event:
    // start it on a line of its own.
    let torn = {
        use std::os::unix::fs::FileExt;
        let len = file
            .metadata()
            .safe("cannot inspect the reset journal")?
            .len();
        let mut last = [0u8; 1];
        len > 0
            && file
                .read_at(&mut last, len - 1)
                .safe("cannot read the reset journal")?
                == 1
            && last[0] != b'\n'
    };
    let mut line = if torn { vec![b'\n'] } else { Vec::new() };
    line.extend(serde_json::to_vec(event).safe("cannot encode a reset event")?);
    line.push(b'\n');
    file.write_all(&line)
        .safe("cannot write the reset journal")?;
    file.sync_all().safe("cannot sync the reset journal")?;
    if new {
        std::fs::File::open(&store.root)
            .and_then(|d| d.sync_all())
            .safe("cannot sync the store directory")?;
    }
    Ok(())
}
/// The reset lock, for a mode change: waits (up to 60 s) for a running tick
/// to finish, so a change never interleaves with a decision or a send. Take
/// it before the store lock.
pub fn change_lock(store: &Store) -> Result<ResetLock> {
    let end = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(lock) = exclusive(store)? {
            return Ok(lock);
        }
        if std::time::Instant::now() >= end {
            return Err(Error("a Codex reset is in progress; try again in a minute"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}
/// `reset retry`: let a paused redemption be sent again, with the same key.
/// `reset dismiss`: drop it, accepting that its outcome stays unknown; with
/// none pending, end a reset still being verified.
/// Caller holds the reset lock (`change_lock`) and the store lock.
pub fn settle_paused(store: &Store, dismiss: bool) -> Result<Option<String>> {
    let mut log = load(store)?;
    let Some(mut pending) = log.pending.take() else {
        // `dismiss` also ends a reset still being verified: with resets
        // off nothing else would (a step holds first), and a re-login of
        // another account must not wait on it forever.
        let Some(verifying) = log.verifying.take().filter(|_| dismiss) else {
            return Ok(None);
        };
        append(
            store,
            &Event::Unverified {
                at: crate::now(),
                key: verifying.key.clone(),
                why: "dismissed by the user".into(),
            },
        )?;
        store::json_write(&log_path(store), &log)?;
        return Ok(Some(verifying.label));
    };
    let at = crate::now();
    let label = pending.label.clone();
    if dismiss {
        append(
            store,
            &Event::Dismissed {
                at,
                key: pending.idempotency_key.clone(),
            },
        )?;
        log.push(Record {
            at,
            label: label.clone(),
            outcome: "dismissed".into(),
            weekly_resets_at: Some(pending.weekly_resets_at),
            reason: "the user dropped a redeem request whose outcome is unknown".into(),
            pre: pending.pre,
            post: None,
        });
    } else {
        append(
            store,
            &Event::Resumed {
                at,
                key: pending.idempotency_key.clone(),
            },
        )?;
        pending.paused = None;
        pending.reconcile = true;
        pending.retry_at = at;
        log.skipped.retain(|s| s.label != pending.label);
        log.pending = Some(pending);
    }
    store::json_write(&log_path(store), &log)?;
    Ok(Some(label))
}
/// Sets one provider's reset mode. Only Codex has a reset log: `codex reset
/// off` clears its halt and stops a pending redemption (dropped if never
/// sent, paused with its key if sent); other modes, and every Claude
/// setting, leave the log alone. Caller holds the reset lock and the
/// store lock.
pub fn set_mode(
    store: &Store,
    provider: Provider,
    settings: &mut Auto,
    mode: AutoReset,
) -> Result<()> {
    if provider != Provider::Codex && mode != AutoReset::Off {
        return Err(Error("usage-limit resets are only supported for Codex"));
    }
    settings.auto_reset = mode;
    if provider == Provider::Codex && mode == AutoReset::Off {
        let mut log = load(store)?;
        if log.halted.is_some() {
            append(store, &Event::Unhalted { at: crate::now() })?;
        }
        let (changed, event) = log.turn_off(crate::now());
        if let Some(event) = event {
            append(store, &event)?;
        }
        if changed {
            store::json_write(&log_path(store), &log)?;
        }
    }
    Ok(())
}

struct StorePort<'a> {
    store: &'a Store,
}
impl Port for StorePort<'_> {
    fn refresh(&mut self, account: &Account) -> Result<Cached> {
        usage::cached_for_reset(self.store, account, None)
    }
    fn refresh_since(&mut self, account: &Account, since: u64) -> Result<Cached> {
        usage::cached_for_reset(self.store, account, Some(since))
    }
    fn reread(&mut self, account: &Account, since: u64, after: u64) -> Result<Cached> {
        let since = since.max(crate::now().saturating_sub(after));
        usage::cached_for_reset(self.store, account, Some(since))
    }
    fn redeem(
        &mut self,
        account: &Account,
        idempotency_key: &str,
        credit_id: &str,
    ) -> Result<Value> {
        let _ = crate::refresh::refresh(self.store, account, crate::now(), false);
        let home = {
            let _lock = self.store.lock()?;
            let profile = self.store.profile(account.provider, &account.label)?;
            usage::access_only_home(account, &profile)?
        };
        let diagnostic = std::cell::Cell::new(usage::Failure::new("codex-rpc-unavailable"));
        usage::codex_request_within(
            home.path(),
            &diagnostic,
            &[],
            METHOD,
            serde_json::json!({"idempotencyKey": idempotency_key, "creditId": credit_id}),
            RPC_TIMEOUT,
        )
    }
    fn save(&mut self, log: &ResetLog) -> Result<()> {
        let _lock = self.store.lock()?;
        store::json_write(&log_path(self.store), log)
    }
    fn journal(&mut self, event: &Event) -> Result<()> {
        append(self.store, event)
    }
    fn mode(&mut self) -> Result<AutoReset> {
        let _lock = self.store.lock()?;
        Ok(self
            .store
            .load()?
            .auto
            .get(&Provider::Codex)
            .map(|a| a.auto_reset)
            .unwrap_or_default())
    }
    fn new_key(&mut self) -> Result<String> {
        use ring::rand::SecureRandom;
        let mut bytes = [0u8; 16];
        ring::rand::SystemRandom::new()
            .fill(&mut bytes)
            .safe("cannot create a reset idempotency key")?;
        bytes[6] = (bytes[6] & 15) | 64;
        bytes[8] = (bytes[8] & 63) | 128;
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        Ok(format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        ))
    }
}

/// One reset step: reads every Codex account's usage through the shared
/// cache and runs one step. The monitor runs it every tick, and a `run
/// --auto` supervisor while no account has room; both go through this one
/// function, so the same mode, refresh-owner check, reset lock and journal
/// apply. Off reads nothing, nor does a follower. A second process skips the
/// step while another holds the reset lock.
pub fn tick(store: &Store, provider: Provider) -> Result<Option<Step>> {
    let settings = {
        let _lock = store.lock()?;
        store
            .load()?
            .auto
            .get(&provider)
            .cloned()
            .unwrap_or_default()
    };
    if settings.auto_reset == AutoReset::Off || provider != Provider::Codex {
        return Ok(None);
    }
    let Some(_exclusive) = exclusive(store)? else {
        return Ok(None);
    };
    let follower = crate::coordination::follower(store)?;
    if follower {
        return Ok(Some(Step::Held {
            hold: Hold::Follower,
        }));
    }
    let (entries, settings) = crate::runner::observations(store, provider)?;
    let mut log = {
        let _lock = store.lock()?;
        load(store)?
    };
    step(
        &mut StorePort { store },
        provider,
        &settings,
        entries,
        &mut log,
        follower,
        crate::now(),
    )
    .map(Some)
}
/// The held reset lock (`codex-reset.lock`), unlocked explicitly when
/// dropped: a process forked meanwhile shares the open file until it
/// execs, and closing ours alone would leave the lock held through it (as
/// `store::Guard` does for the store's locks).
pub struct ResetLock(std::fs::File);
impl Drop for ResetLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

fn exclusive(store: &Store) -> Result<Option<ResetLock>> {
    use fs2::FileExt;
    use std::os::unix::fs::OpenOptionsExt;
    let path = store.root.join("codex-reset.lock");
    store::no_links(&path)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .safe("cannot open reset lock")?;
    Ok(file.try_lock_exclusive().is_ok().then_some(ResetLock(file)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::{Usage, Window};

    const AT: u64 = 1_800_000_000;
    const DAY: u64 = 86_400;

    fn codex(label: &str) -> Account {
        Account {
            provider: Provider::Codex,
            label: label.into(),
        }
    }
    fn credit(id: &str, expires_at: Option<u64>) -> ResetCredit {
        ResetCredit {
            id: id.into(),
            status: "available".into(),
            reset_type: "codexRateLimits".into(),
            expires_at,
            title: Some("Full reset (Weekly + 5 hr)".into()),
            description: Some("Ready to redeem".into()),
        }
    }
    /// A fresh Codex reading: weekly at `weekly`% resetting in `days`.
    fn cache(weekly: f64, days: Option<u64>, credits: Vec<ResetCredit>) -> Cached {
        Cached {
            usage: Usage {
                windows: vec![
                    Window {
                        name: "session".into(),
                        used_percent: 12.0,
                        resets_at: Some(AT + 3600),
                        duration_minutes: Some(300),
                        codex_slot: Some(0),
                    },
                    Window {
                        name: "weekly".into(),
                        used_percent: weekly,
                        resets_at: days.map(|d| AT + d * DAY),
                        duration_minutes: Some(10080),
                        codex_slot: Some(1),
                    },
                ],
                available_usage_resets: Some(credits.len() as u64),
                reset_credits: credits,
                reset_credits_listed: true,
                ..Default::default()
            },
            fetched_at: AT,
            next_poll_at: AT + 180,
            last_attempt: AT,
            ..Default::default()
        }
    }
    fn settings(mode: AutoReset) -> Auto {
        Auto {
            auto_reset: mode,
            ..Default::default()
        }
    }
    fn exhausted() -> Vec<(Account, Cached)> {
        vec![
            (
                codex("three"),
                cache(100.0, Some(3), vec![credit("c3", None)]),
            ),
            (
                codex("six"),
                cache(100.0, Some(6), vec![credit("c6", None)]),
            ),
            (
                codex("one"),
                cache(100.0, Some(1), vec![credit("c1", None)]),
            ),
        ]
    }
    fn pick(entries: &[(Account, Cached)]) -> std::result::Result<ResetDecision, Refusal> {
        decide(
            Provider::Codex,
            &settings(AutoReset::On),
            entries,
            &ResetLog::default(),
            AT,
        )
    }

    #[test]
    fn all_exhausted_resets_the_account_whose_weekly_window_resets_farthest_away() {
        let decision = pick(&exhausted()).unwrap();
        assert_eq!(decision.label, "six");
        assert_eq!(decision.credit_id, "c6");
        assert_eq!(decision.weekly_resets_at, AT + 6 * DAY);
        assert!(
            decision.reason.contains("all 3 usable Codex accounts"),
            "{}",
            decision.reason
        );
        // Entry order does not matter.
        let mut reversed = exhausted();
        reversed.reverse();
        assert_eq!(pick(&reversed).unwrap().label, "six");
    }

    #[test]
    fn any_account_with_weekly_headroom_means_no_reset() {
        for (index, used) in [(0, 99.9), (1, 0.0), (2, 50.0)] {
            let mut entries = exhausted();
            entries[index].1 = cache(used, Some(2), vec![credit("x", None)]);
            assert_eq!(
                pick(&entries),
                Err(Hold::Headroom {
                    label: entries[index].0.label.clone()
                }
                .into())
            );
        }
        // Policy (audit F4): a reserved or signed-out account is not
        // pool-usable, so its room neither blocks a reset nor gets one.
        let mut entries = exhausted();
        entries[2].1 = cache(10.0, Some(1), vec![]);
        let mut reserved = settings(AutoReset::On);
        reserved.reserved = vec![entries[2].0.label.clone()];
        let decision = decide(
            Provider::Codex,
            &reserved,
            &entries,
            &ResetLog::default(),
            AT,
        );
        assert!(decision.is_ok_and(|d| d.label != entries[2].0.label));
        let mut entries = exhausted();
        entries[2].1 = cache(10.0, Some(1), vec![]);
        entries[2].1.error = Some("refresh-invalid-grant".into());
        assert!(pick(&entries).is_ok_and(|d| d.label != entries[2].0.label));
    }

    #[test]
    fn a_full_session_window_with_weekly_headroom_is_not_out_of_usage_by_default() {
        let mut entries = exhausted();
        entries[0].1.usage.windows[0].used_percent = 100.0;
        entries[0].1.usage.windows[1].used_percent = 70.0;
        // By default a reset needs every usable account out of WEEKLY usage.
        assert!(matches!(
            pick(&entries),
            Err(Refusal::Hold(Hold::Headroom { .. }))
        ));
        // A pool that is only 5-hour-limited spends nothing.
        let mut session_only = exhausted();
        for (_, c) in &mut session_only {
            c.usage.windows[0].used_percent = 100.0;
            c.usage.windows[1].used_percent = 70.0;
        }
        assert!(matches!(
            pick(&session_only),
            Err(Refusal::Hold(Hold::Headroom { .. }))
        ));
        // With the explicit opt-in, a used-up 5-hour window
        // counts, and its quota comes back when that window resets.
        let mut opted = settings(AutoReset::On);
        opted.reset_session_windows = true;
        let usable = guard(&entries, &opted, AT).unwrap();
        assert_eq!(usable[0], (0, AT + 3600));
        assert!(
            decide(
                Provider::Codex,
                &opted,
                &session_only,
                &ResetLog::default(),
                AT
            )
            .is_ok()
        );
        // Weekly out beats a near session: 7 days outrank 3 days.
        let weekly = |d| cache(100.0, Some(d), vec![credit(&format!("w{d}"), None)]);
        let entries = vec![(codex("three"), weekly(3)), (codex("seven"), weekly(7))];
        assert_eq!(pick(&entries).unwrap().label, "seven");
    }

    #[test]
    fn a_backend_that_denies_ordinary_usage_counts_as_out_of_usage() {
        use crate::usage::OrdinaryUsage;
        let mut entries = exhausted();
        entries[0].1.usage.windows[1].used_percent = 40.0;
        assert!(matches!(
            pick(&entries),
            Err(Refusal::Hold(Hold::Headroom { .. }))
        ));
        // Denied with weekly room: under the weekly-only default a hold,
        // whatever explains the denial (here a used-up 5-hour window or
        // nothing visible).
        entries[0].1.usage.ordinary_usage = OrdinaryUsage::Denied;
        for session in [12.0, 100.0] {
            entries[0].1.usage.windows[0].used_percent = session;
            assert!(matches!(
                pick(&entries),
                Err(Refusal::Hold(Hold::Headroom { .. }))
            ));
        }
        // With the session opt-in, a denial counts.
        let mut opted = settings(AutoReset::On);
        opted.reset_session_windows = true;
        assert!(decide(Provider::Codex, &opted, &entries, &ResetLog::default(), AT).is_ok());
        entries[0].1.usage.windows[0].used_percent = 12.0;
        // Allowed or unreported: the percentages decide.
        for ordinary in [OrdinaryUsage::Allowed, OrdinaryUsage::NotReported] {
            entries[0].1.usage.ordinary_usage = ordinary;
            assert!(matches!(
                pick(&entries),
                Err(Refusal::Hold(Hold::Headroom { .. }))
            ));
        }
    }

    #[test]
    fn unknown_usage_or_reset_time_means_no_reset() {
        let unknown = |change: &dyn Fn(&mut Cached)| {
            let mut entries = exhausted();
            change(&mut entries[0].1);
            pick(&entries)
        };
        let expected = Err(Hold::UsageUnknown {
            label: "three".into(),
        }
        .into());
        // Stale reading, failed reading, and a passed reset.
        assert_eq!(unknown(&|c| c.fetched_at = AT - 601), expected);
        assert_eq!(unknown(&|c| c.error = Some("http-429".into())), expected);
        assert_eq!(
            unknown(&|c| c.usage.windows[0].resets_at = Some(AT)),
            expected
        );
        // An account never read.
        assert_eq!(unknown(&|c| *c = Cached::default()), expected);
    }

    #[test]
    fn ties_break_by_soonest_credit_expiry_then_label() {
        let entries = vec![
            (
                codex("b"),
                cache(100.0, Some(6), vec![credit("b1", Some(AT + 9 * DAY))]),
            ),
            (codex("a"), cache(100.0, Some(6), vec![credit("a1", None)])),
            (
                codex("c"),
                cache(100.0, Some(6), vec![credit("c1", Some(AT + 2 * DAY))]),
            ),
        ];
        assert_eq!(pick(&entries).unwrap().label, "c");
        let entries = vec![
            (codex("b"), cache(100.0, Some(6), vec![credit("b1", None)])),
            (codex("a"), cache(100.0, Some(6), vec![credit("a1", None)])),
        ];
        assert_eq!(pick(&entries).unwrap().label, "a");
        // Within an account the soonest-expiring credit goes first.
        let entries = vec![(
            codex("a"),
            cache(
                100.0,
                Some(6),
                vec![
                    credit("late", Some(AT + 20 * DAY)),
                    credit("soon", Some(AT + DAY)),
                ],
            ),
        )];
        assert_eq!(pick(&entries).unwrap().credit_id, "soon");
    }

    #[test]
    fn no_allowance_means_no_reset() {
        let mut entries = exhausted();
        for (_, c) in &mut entries {
            c.usage.available_usage_resets = Some(0);
        }
        assert_eq!(pick(&entries), Err(Hold::NoCredit.into()));
        // Audit F1: an unknown count, a count without details (null), or a
        // count the listed rows don't explain is unknown, never "none". It
        // defers when that account could outrank the best known one.
        let deferred = |change: &dyn Fn(&mut Cached)| {
            let mut entries = exhausted();
            for (_, c) in &mut entries {
                change(c);
            }
            pick(&entries)
        };
        let unknown = Err(Hold::AvailabilityUnknown {
            label: "six".into(),
        }
        .into());
        assert_eq!(
            deferred(&|c| c.usage.available_usage_resets = None),
            unknown
        );
        assert_eq!(deferred(&|c| c.usage.reset_credits_listed = false), unknown);
        assert_eq!(deferred(&|c| c.usage.reset_credits.clear()), unknown);
        // Unknown only on a nearer account: the farthest known one goes.
        let mut entries = exhausted();
        let near = entries.iter().position(|(a, _)| a.label != "six").unwrap();
        entries[near].1.usage.available_usage_resets = None;
        assert_eq!(pick(&entries).unwrap().label, "six");
        // Unknown on the farthest one: wait for it to be known.
        let mut entries = exhausted();
        let six = entries.iter().position(|(a, _)| a.label == "six").unwrap();
        entries[six].1.usage.reset_credits_listed = false;
        assert_eq!(pick(&entries), unknown);
        // Redeemed, redeeming, expired and unknown-type credits are not available.
        let mut entries = exhausted();
        entries.truncate(1);
        let credits = &mut entries[0].1.usage.reset_credits;
        credits[0].status = "redeemed".into();
        credits.push(ResetCredit {
            status: "redeeming".into(),
            ..credit("r", None)
        });
        credits.push(credit("expired", Some(AT)));
        credits.push(ResetCredit {
            reset_type: "unknown".into(),
            ..credit("u", None)
        });
        // The count says one is available but no listed row is: unknown.
        assert_eq!(
            pick(&entries),
            Err(Hold::AvailabilityUnknown {
                label: "three".into()
            }
            .into())
        );
        entries[0].1.usage.available_usage_resets = Some(0);
        assert_eq!(pick(&entries), Err(Hold::NoCredit.into()));
        // The farthest account without a credit falls through to the next.
        let mut entries = exhausted();
        entries[1].1.usage.available_usage_resets = Some(0);
        assert_eq!(pick(&entries).unwrap().label, "three");
    }

    #[test]
    fn reserved_and_skipped_accounts_are_not_reset() {
        let mut reserved = settings(AutoReset::On);
        reserved.reserved = vec!["six".into()];
        let entries = exhausted();
        assert_eq!(
            decide(
                Provider::Codex,
                &reserved,
                &entries,
                &ResetLog::default(),
                AT
            )
            .unwrap()
            .label,
            "three"
        );
        let mut log = ResetLog::default();
        log.skip("six", AT + 6 * DAY);
        assert_eq!(
            decide(
                Provider::Codex,
                &settings(AutoReset::On),
                &entries,
                &log,
                AT
            )
            .unwrap()
            .label,
            "three"
        );
    }

    #[test]
    fn off_claude_halted_and_cooldown_never_decide() {
        let entries = exhausted();
        let log = ResetLog::default();
        assert_eq!(
            decide(
                Provider::Codex,
                &settings(AutoReset::Off),
                &entries,
                &log,
                AT
            ),
            Err(Hold::Off.into())
        );
        assert!(
            decide(
                Provider::Codex,
                &settings(AutoReset::DryRun),
                &entries,
                &log,
                AT
            )
            .is_ok()
        );
        let claude: Vec<_> = entries
            .iter()
            .map(|(a, c)| {
                (
                    Account {
                        provider: Provider::Claude,
                        label: a.label.clone(),
                    },
                    c.clone(),
                )
            })
            .collect();
        assert_eq!(
            decide(
                Provider::Claude,
                &settings(AutoReset::On),
                &claude,
                &log,
                AT
            ),
            Err(Hold::Unsupported.into())
        );
        // Claude entries never count as Codex accounts.
        assert_eq!(
            decide(Provider::Codex, &settings(AutoReset::On), &claude, &log, AT),
            Err(Hold::NoAccounts.into())
        );
        let halted = ResetLog {
            halted: Some("synthetic".into()),
            ..Default::default()
        };
        assert_eq!(
            decide(
                Provider::Codex,
                &settings(AutoReset::On),
                &entries,
                &halted,
                AT
            ),
            Err(Hold::Halted.into())
        );
        let mut recent = ResetLog::default();
        recent.push(Record {
            at: AT - 10,
            label: "six".into(),
            outcome: "reset".into(),
            weekly_resets_at: None,
            reason: String::new(),
            pre: None,
            post: None,
        });
        assert_eq!(
            decide(
                Provider::Codex,
                &settings(AutoReset::On),
                &entries,
                &recent,
                AT
            ),
            Err(Hold::Cooldown {
                until: AT - 10 + COOLDOWN
            }
            .into())
        );
        // The cooldown ends exactly one hour after the attempt.
        recent.history[0].at = AT - COOLDOWN;
        assert!(
            decide(
                Provider::Codex,
                &settings(AutoReset::On),
                &entries,
                &recent,
                AT
            )
            .is_ok()
        );
    }

    #[test]
    fn money_wording_refuses_and_plain_reset_wording_passes() {
        for text in [
            "Buy more usage",
            "Purchase a reset",
            "Uses 5 credits",
            "Add credits to continue",
            "add-credits",
            "Upgrade to Pro",
            "Billing: $5",
            "Extra usage",
            "Pay to reset",
            "Charged to your card",
            "Subscribe for more",
            "€4",
        ] {
            assert!(mentions_money(text), "{text}");
        }
        for text in [
            "Full reset (Weekly + 5 hr)",
            "Ready to redeem",
            "Reset your current usage limits",
            "Expires 3 Dec 2026",
        ] {
            assert!(!mentions_money(text), "{text}");
        }
        let mut entries = exhausted();
        entries[0].1.usage.reset_credits[0].description = Some("Purchase more usage".into());
        assert_eq!(
            pick(&entries),
            Err(Refusal::Money {
                label: "three".into()
            })
        );
        let mut entries = exhausted();
        entries[2].1.usage.reset_credits[0].title = Some("Upgrade for resets".into());
        assert!(matches!(pick(&entries), Err(Refusal::Money { .. })));
    }

    #[derive(Default)]
    struct Fake {
        refreshed: Vec<String>,
        /// Each redeem call: (label, key, credit id), with the log as saved before it.
        redeemed: Vec<(String, String, String, Option<Pending>)>,
        responses: Vec<Result<Value>>,
        after: Option<Cached>,
        before: Option<Cached>,
        saved: Vec<ResetLog>,
        keys: u32,
        /// When set, a fresh read is stamped with this time.
        clock: Option<u64>,
        /// Reads return a reading this many seconds older than the clock
        /// (a usage lock that timed out hands back the cached one).
        lag: u64,
        journal: Vec<Event>,
        /// The mode as stored, if not the one the step runs with.
        stored_mode: Option<AutoReset>,
        /// Reads after a redeem call that fail first.
        failing_reads: u32,
        pauses: Vec<u64>,
        /// Each in-step re-read: (label, seconds since the last read).
        rereads: Vec<(String, u64)>,
        /// Reads after a redeem call, in order, before `after` applies.
        after_reads: Vec<Cached>,
        /// Seconds a redeem request takes on the fake clock.
        redeem_secs: u64,
        /// Each wait for the clock to pass a second.
        waited_past: Vec<u64>,
        /// Each `refresh_since`: the time a reading must be newer than.
        sinces: Vec<u64>,
    }
    impl Port for Fake {
        /// `before` until a redeem call, then `after` if given.
        fn refresh(&mut self, account: &Account) -> Result<Cached> {
            self.refreshed.push(account.label.clone());
            if !self.redeemed.is_empty() && self.failing_reads > 0 {
                self.failing_reads -= 1;
                return Err(Error("synthetic refresh failure"));
            }
            let next = match &self.after {
                _ if !self.redeemed.is_empty() && !self.after_reads.is_empty() => {
                    Some(self.after_reads.remove(0))
                }
                Some(after) if !self.redeemed.is_empty() => Some(after.clone()),
                _ => self.before.clone(),
            };
            let mut next = next.ok_or(Error("synthetic refresh failure"))?;
            if let Some(clock) = self.clock {
                next.fetched_at = clock.saturating_sub(self.lag);
            }
            Ok(next)
        }
        fn redeem(&mut self, account: &Account, key: &str, credit: &str) -> Result<Value> {
            let persisted = self.saved.last().and_then(|log| log.pending.clone());
            if let Some(clock) = self.clock.as_mut() {
                *clock += self.redeem_secs;
            }
            self.redeemed
                .push((account.label.clone(), key.into(), credit.into(), persisted));
            if self.responses.is_empty() {
                return Err(Error("synthetic timeout"));
            }
            self.responses.remove(0)
        }
        fn save(&mut self, log: &ResetLog) -> Result<()> {
            self.saved.push(log.clone());
            Ok(())
        }
        fn new_key(&mut self) -> Result<String> {
            self.keys += 1;
            Ok(format!("synthetic-key-{}", self.keys))
        }
        fn journal(&mut self, event: &Event) -> Result<()> {
            self.journal.push(event.clone());
            Ok(())
        }
        fn mode(&mut self) -> Result<AutoReset> {
            Ok(self.stored_mode.unwrap_or(AutoReset::On))
        }
        fn pause(&mut self, secs: u64) {
            self.pauses.push(secs);
        }
        fn refresh_since(&mut self, account: &Account, since: u64) -> Result<Cached> {
            self.sinces.push(since);
            self.refresh(account)
        }
        fn reread(&mut self, account: &Account, _since: u64, after: u64) -> Result<Cached> {
            self.rereads.push((account.label.clone(), after));
            self.refresh(account)
        }
        fn now(&mut self) -> u64 {
            self.clock.unwrap_or(AT)
        }
        fn wait_past(&mut self, second: u64) {
            self.waited_past.push(second);
            if let Some(clock) = self.clock.as_mut() {
                *clock = (*clock).max(second + 1);
            }
        }
    }
    /// One step over `exhausted()`, read just now.
    fn run(fake: &mut Fake, mode: AutoReset, log: &mut ResetLog, at: u64) -> Step {
        fake.clock = Some(at);
        let mut entries = exhausted();
        for (_, c) in &mut entries {
            c.fetched_at = at;
        }
        step(
            fake,
            Provider::Codex,
            &settings(mode),
            entries,
            log,
            false,
            at,
        )
        .unwrap()
    }

    #[test]
    fn dry_run_only_logs_what_it_would_reset_and_never_redeems() {
        let mut fake = Fake::default();
        let mut log = ResetLog::default();
        let first = run(&mut fake, AutoReset::DryRun, &mut log, AT);
        let Step::WouldReset { decision, logged } = &first else {
            panic!("{first:?}");
        };
        assert!(*logged);
        assert_eq!(decision.label, "six");
        assert_eq!(
            first.message(AT).unwrap(),
            "aswap: dry-run: would reset codex:six (weekly resets in 6d0h; all Codex accounts exhausted)"
        );
        // The same decision is not logged again every tick.
        let again = run(&mut fake, AutoReset::DryRun, &mut log, AT + 180);
        assert!(matches!(again, Step::WouldReset { logged: false, .. }));
        assert!(again.message(AT + 180).is_none());
        assert!(fake.redeemed.is_empty() && fake.refreshed.is_empty());
        assert_eq!(log.history.len(), 1);
        assert_eq!(log.history[0].outcome, "dry-run");
        assert!(log.pending.is_none());
        // Off does nothing at all.
        let mut off = Fake::default();
        assert_eq!(
            run(&mut off, AutoReset::Off, &mut ResetLog::default(), AT),
            Step::Held { hold: Hold::Off }
        );
        assert!(off.saved.is_empty() && off.refreshed.is_empty());
    }

    #[test]
    fn on_persists_the_key_then_redeems_exactly_once_and_records_pre_and_post_usage() {
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            after: Some(cache(0.0, Some(7), vec![])),
            responses: vec![Ok(serde_json::json!({"outcome": "reset"}))],
            ..Default::default()
        };
        let mut log = ResetLog::default();
        let done = run(&mut fake, AutoReset::On, &mut log, AT);
        assert!(
            matches!(&done, Step::Reset { decision, outcome, .. } if decision.label == "six" && outcome == "reset")
        );
        assert_eq!(fake.redeemed.len(), 1);
        let (label, key, credit_id, persisted) = &fake.redeemed[0];
        assert_eq!((label.as_str(), credit_id.as_str()), ("six", "c6"));
        let persisted = persisted.as_ref().expect("key persisted before the call");
        assert_eq!(&persisted.idempotency_key, key);
        assert_eq!(persisted.attempts, 1);
        // Pre-read before spending, post-read after.
        assert_eq!(fake.refreshed, ["six", "six"]);
        let record = log.history.last().unwrap();
        assert_eq!(record.outcome, "reset");
        assert_eq!(record.pre.as_ref().unwrap().windows[1].used_percent, 100.0);
        assert_eq!(record.post.as_ref().unwrap().windows[1].used_percent, 0.0);
        assert!(log.pending.is_none());
        let message = done.message(AT).unwrap();
        assert!(message.contains("reset codex:six") && !message.contains("synthetic-key"));
        // The cooldown stops a second reset even if the cache still looks exhausted.
        let next = run(&mut fake, AutoReset::On, &mut log, AT + 180);
        assert!(matches!(
            next,
            Step::Held {
                hold: Hold::Cooldown { .. }
            }
        ));
        assert_eq!(fake.redeemed.len(), 1);
        // The serialized log never carries the key outside `pending`.
        let summary = log.summary().to_string();
        assert!(!summary.contains("synthetic-key") && !summary.contains("c6"));
    }

    #[test]
    fn on_rechecks_fresh_usage_before_spending() {
        // The fresh read shows the account has room again: nothing is redeemed.
        let mut fake = Fake {
            before: Some(cache(40.0, Some(6), vec![credit("c6", None)])),
            ..Default::default()
        };
        let mut log = ResetLog::default();
        assert_eq!(
            run(&mut fake, AutoReset::On, &mut log, AT),
            Step::Held {
                hold: Hold::Headroom {
                    label: "six".into()
                }
            }
        );
        // The fresh read fails: nothing is redeemed either.
        let mut failing = Fake::default();
        assert!(matches!(
            run(&mut failing, AutoReset::On, &mut log, AT),
            Step::Held {
                hold: Hold::UsageUnknown { .. }
            }
        ));
        assert!(fake.redeemed.is_empty() && failing.redeemed.is_empty());
        assert!(log.pending.is_none());
    }

    #[test]
    fn failures_back_off_reuse_the_key_and_give_up_until_the_next_window() {
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            ..Default::default()
        };
        let mut log = ResetLog::default();
        let first = run(&mut fake, AutoReset::On, &mut log, AT);
        assert_eq!(
            first,
            Step::Failed {
                label: "six".into(),
                attempts: 1,
                retry_at: Some(AT + RETRY_BASE)
            }
        );
        // No retry before the backoff, and no new decision meanwhile.
        assert!(matches!(
            run(&mut fake, AutoReset::On, &mut log, AT + 60),
            Step::Waiting { .. }
        ));
        assert_eq!(fake.redeemed.len(), 1);
        let second = run(&mut fake, AutoReset::On, &mut log, AT + RETRY_BASE);
        assert!(
            matches!(second, Step::Failed { attempts: 2, retry_at: Some(r), .. } if r == AT + 3 * RETRY_BASE)
        );
        let third = run(&mut fake, AutoReset::On, &mut log, AT + 3 * RETRY_BASE);
        // Audit F2: out of attempts, it pauses and keeps its key.
        assert!(matches!(third, Step::Paused { .. }), "{third:?}");
        assert_eq!(fake.redeemed.len(), 3);
        // Every retry reused the first key and credit.
        assert!(
            fake.redeemed
                .iter()
                .all(|(l, k, c, _)| l == "six" && k == "synthetic-key-1" && c == "c6")
        );
        assert_eq!(fake.keys, 1);
        let kept = log.pending.as_ref().unwrap();
        assert_eq!(
            (kept.idempotency_key.as_str(), kept.attempts),
            ("synthetic-key-1", 3)
        );
        assert!(kept.paused.is_some());
        assert!(log.skipped("six", AT + 5 * DAY));
        // Paused: nothing is sent or decided until `reset retry`/`dismiss`.
        assert!(matches!(
            run(&mut fake, AutoReset::On, &mut log, AT + 3 * RETRY_BASE + 1),
            Step::Held {
                hold: Hold::Unresolved { .. }
            }
        ));
        assert_eq!(fake.redeemed.len(), 3);
        // The journal holds the intent, three attempts and the pause.
        let kinds: Vec<_> = fake
            .journal
            .iter()
            .map(|e| match e {
                Event::Intent { .. } => "intent",
                Event::Attempt { .. } => "attempt",
                Event::Paused { .. } => "paused",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["intent", "attempt", "attempt", "attempt", "paused"]);
    }

    #[test]
    fn a_sent_reset_whose_accounts_regained_room_is_paused_with_its_key() {
        let mut log = ResetLog {
            pending: Some(Pending {
                label: "six".into(),
                credit_id: "c6".into(),
                idempotency_key: "synthetic-key-1".into(),
                weekly_resets_at: AT + 6 * DAY,
                reason: String::new(),
                started_at: AT - 900,
                attempts: 1,
                retry_at: AT - 1,
                pre: None,
                paused: None,
                reconcile: false,
                last_attempt_at: None,
            }),
            ..Default::default()
        };
        let mut entries = exhausted();
        entries[1].1 = cache(0.0, Some(7), vec![]);
        let mut fake = Fake::default();
        let held = step(
            &mut fake,
            Provider::Codex,
            &settings(AutoReset::On),
            entries,
            &mut log,
            false,
            AT,
        )
        .unwrap();
        // It was sent once and may have spent a credit: kept, paused, with
        // its key; nothing is sent.
        assert!(matches!(held, Step::Paused { .. }), "{held:?}");
        assert!(fake.redeemed.is_empty());
        let kept = log.pending.as_ref().unwrap();
        assert_eq!(kept.idempotency_key, "synthetic-key-1");
        assert!(kept.paused.is_some());
        assert_eq!(log.history.last().unwrap().outcome, "paused");
        assert!(
            matches!(fake.journal.as_slice(), [Event::Paused { key, .. }] if key == "synthetic-key-1")
        );
    }

    #[test]
    fn declined_outcomes_are_not_retried_this_window() {
        for (response, outcome) in [
            ("nothingToReset", "nothing-to-reset"),
            ("noCredit", "no-credit"),
        ] {
            let mut fake = Fake {
                before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
                responses: vec![Ok(serde_json::json!({ "outcome": response }))],
                ..Default::default()
            };
            let mut log = ResetLog::default();
            assert_eq!(
                run(&mut fake, AutoReset::On, &mut log, AT),
                Step::Declined {
                    label: "six".into(),
                    outcome: outcome.into()
                }
            );
            assert!(log.skipped("six", AT + DAY));
            assert!(log.pending.is_none());
            // Declined outcomes did not spend, so no cooldown: the next account is chosen.
            fake.before = Some(cache(100.0, Some(3), vec![credit("c3", None)]));
            fake.redeemed.clear();
            fake.responses = vec![Ok(serde_json::json!({ "outcome": "reset" }))];
            fake.after = Some(cache(0.0, Some(7), vec![]));
            let next = run(&mut fake, AutoReset::On, &mut log, AT + 180);
            assert!(matches!(next, Step::Reset { decision, .. } if decision.label == "three"));
        }
    }

    #[test]
    fn money_in_an_offer_or_a_response_refuses_and_halts() {
        // An offer mentioning money: no call, halted in `on`.
        let mut entries = exhausted();
        entries[1].1.usage.reset_credits[0].title = Some("Buy a reset".into());
        let mut fake = Fake::default();
        let mut log = ResetLog::default();
        let refused = step(
            &mut fake,
            Provider::Codex,
            &settings(AutoReset::On),
            entries.clone(),
            &mut log,
            false,
            AT,
        )
        .unwrap();
        assert_eq!(
            refused,
            Step::Refused {
                label: "six".into(),
                halted: true
            }
        );
        assert!(fake.redeemed.is_empty() && log.halted.is_some());
        assert!(matches!(
            run(&mut fake, AutoReset::On, &mut log, AT + 180),
            Step::Held { hold: Hold::Halted }
        ));
        // Dry-run reports the refusal once without halting.
        let mut dry = ResetLog::default();
        let refused = step(
            &mut fake,
            Provider::Codex,
            &settings(AutoReset::DryRun),
            entries,
            &mut dry,
            false,
            AT,
        )
        .unwrap();
        assert_eq!(
            refused,
            Step::Refused {
                label: "six".into(),
                halted: false
            }
        );
        assert!(dry.halted.is_none());
        // A response mentioning money halts after the call.
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            responses: vec![Ok(
                serde_json::json!({"outcome": "reset", "upsell": "Purchase extra usage"}),
            )],
            ..Default::default()
        };
        let mut log = ResetLog::default();
        assert!(matches!(
            run(&mut fake, AutoReset::On, &mut log, AT),
            Step::Refused { halted: true, .. }
        ));
        assert_eq!(log.history.last().unwrap().outcome, "refused-response");
        assert!(log.pending.is_none() && log.halted.is_some());
    }

    #[test]
    fn followers_and_claude_never_step() {
        let mut fake = Fake::default();
        let mut log = ResetLog::default();
        assert_eq!(
            step(
                &mut fake,
                Provider::Codex,
                &settings(AutoReset::On),
                exhausted(),
                &mut log,
                true,
                AT
            )
            .unwrap(),
            Step::Held {
                hold: Hold::Follower
            }
        );
        assert_eq!(
            step(
                &mut fake,
                Provider::Claude,
                &settings(AutoReset::On),
                exhausted(),
                &mut log,
                false,
                AT
            )
            .unwrap(),
            Step::Held {
                hold: Hold::Unsupported
            }
        );
        assert!(fake.redeemed.is_empty() && fake.saved.is_empty());
    }

    fn pending(attempts: u32, retry_at: u64) -> Pending {
        Pending {
            label: "six".into(),
            credit_id: "c6".into(),
            idempotency_key: "synthetic-key-1".into(),
            weekly_resets_at: AT + 6 * DAY,
            reason: "synthetic".into(),
            started_at: AT - 900,
            attempts,
            retry_at,
            pre: None,
            paused: None,
            reconcile: false,
            last_attempt_at: None,
        }
    }
    fn resume_with(
        fake: &mut Fake,
        log: &mut ResetLog,
        entries: Vec<(Account, Cached)>,
        at: u64,
    ) -> Step {
        fake.clock = Some(at);
        step(
            fake,
            Provider::Codex,
            &settings(AutoReset::On),
            entries,
            log,
            false,
            at,
        )
        .unwrap()
    }
    fn exhausted_at(at: u64) -> Vec<(Account, Cached)> {
        let mut entries = exhausted();
        for (_, c) in &mut entries {
            c.fetched_at = at;
        }
        entries
    }

    #[test]
    fn a_crashed_attempt_resends_its_saved_key_and_records_already_redeemed() {
        // Saved before sending, then the monitor died: attempts is still 0.
        let mut log = ResetLog {
            pending: Some(pending(0, AT)),
            ..Default::default()
        };
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            after: Some(cache(0.0, Some(7), vec![])),
            responses: vec![Ok(serde_json::json!({"outcome": "alreadyRedeemed"}))],
            ..Default::default()
        };
        let done = resume_with(&mut fake, &mut log, exhausted_at(AT), AT);
        assert!(matches!(&done, Step::Reset { outcome, .. } if outcome == "already-redeemed"));
        assert_eq!(fake.keys, 0, "no new key");
        assert_eq!(fake.redeemed.len(), 1);
        assert_eq!(fake.redeemed[0].1, "synthetic-key-1");
        // A fresh read before resending, and one after.
        assert_eq!(fake.refreshed, ["six", "six"]);
        assert_eq!(log.history.last().unwrap().outcome, "already-redeemed");
        assert!(log.pending.is_none() && log.cooldown_until().is_some());
    }

    #[test]
    fn a_pending_is_dropped_and_recorded_instead_of_waiting_forever() {
        type Change = fn(&mut Vec<(Account, Cached)>, &mut Auto) -> u64;
        let cases: [(&str, Change); 3] = [
            ("its account was removed", |entries, _| {
                entries.retain(|(a, _)| a.label != "six");
                AT
            }),
            ("its weekly window has passed", |_, _| AT + 6 * DAY),
            ("its account is reserved", |_, settings| {
                settings.reserved = vec!["six".into()];
                AT
            }),
        ];
        for (why, change) in cases {
            for attempts in [0, 2] {
                let mut entries = exhausted_at(AT);
                let mut settings = settings(AutoReset::On);
                let at = change(&mut entries, &mut settings);
                for (_, c) in &mut entries {
                    c.fetched_at = at;
                    // Keep later readings valid past the session reset.
                    c.usage.windows[0].resets_at = Some(at + 3600);
                    c.usage.windows[1].resets_at = Some(at + DAY);
                }
                let mut log = ResetLog {
                    pending: Some(pending(attempts, AT)),
                    ..Default::default()
                };
                let mut fake = Fake::default();
                let held = step(
                    &mut fake,
                    Provider::Codex,
                    &settings,
                    entries,
                    &mut log,
                    false,
                    at,
                )
                .unwrap();
                assert!(
                    fake.redeemed.is_empty() && fake.refreshed.is_empty(),
                    "{why}"
                );
                let record = log.history.last().unwrap();
                assert!(record.reason.contains(why), "{why}: {}", record.reason);
                // A sent request may have spent its credit: it is kept,
                // paused, with its key (audit F2), with a cooldown and skip.
                if attempts > 0 {
                    assert!(matches!(held, Step::Paused { .. }), "{why}: {held:?}");
                    assert!(
                        log.pending.as_ref().is_some_and(|p| p.paused.is_some()),
                        "{why}"
                    );
                    assert_eq!(record.outcome, "paused");
                    assert_eq!(log.cooldown_until(), Some(at + COOLDOWN));
                } else {
                    assert!(
                        matches!(
                            held,
                            Step::Held {
                                hold: Hold::Changed { .. }
                            }
                        ),
                        "{why}"
                    );
                    assert!(log.pending.is_none(), "{why}");
                    assert_eq!(record.outcome, "abandoned");
                    assert_eq!(log.cooldown_until(), None);
                }
            }
        }
    }

    #[test]
    fn a_retry_rechecks_fresh_usage_credit_expiry_and_wording() {
        let retry = |fresh: Cached| {
            let mut log = ResetLog {
                pending: Some(pending(1, AT)),
                ..Default::default()
            };
            let mut fake = Fake {
                before: Some(fresh),
                responses: vec![Ok(serde_json::json!({"outcome": "reset"}))],
                ..Default::default()
            };
            let step = resume_with(&mut fake, &mut log, exhausted_at(AT), AT);
            (step, log, fake)
        };
        // The fresh read shows room: the earlier attempt may have worked.
        // Kept, paused, with its key (audit F2).
        let (held, log, fake) = retry(cache(0.0, Some(7), vec![]));
        assert!(matches!(held, Step::Paused { .. }), "{held:?}");
        assert!(fake.redeemed.is_empty());
        assert_eq!(log.history.last().unwrap().outcome, "paused");
        // The credit expired since.
        let (held, log, fake) = retry(cache(100.0, Some(6), vec![credit("c6", Some(AT))]));
        assert!(matches!(held, Step::Paused { .. }), "{held:?}");
        assert!(fake.redeemed.is_empty());
        assert!(
            log.history
                .last()
                .unwrap()
                .reason
                .contains("its credit has expired")
        );
        // Its wording now mentions money: refuse and halt.
        let mut priced = credit("c6", None);
        priced.description = Some("Purchase this reset".into());
        let (refused, log, fake) = retry(cache(100.0, Some(6), vec![priced]));
        assert_eq!(
            refused,
            Step::Refused {
                label: "six".into(),
                halted: true
            }
        );
        assert!(fake.redeemed.is_empty() && log.halted.is_some());
        // The earlier attempt may have spent: kept, paused, with its key
        // (audit F2), with a cooldown and a skip, before the refusal.
        assert!(log.pending.as_ref().is_some_and(|p| p.paused.is_some()));
        let outcomes: Vec<_> = log.history.iter().map(|r| r.outcome.as_str()).collect();
        assert_eq!(outcomes, ["paused", "refused"]);
        assert_eq!(log.cooldown_until(), Some(AT + COOLDOWN));
        assert!(log.skipped("six", AT + DAY));
        // The fresh read fails: wait, with the key kept.
        let mut log = ResetLog {
            pending: Some(pending(1, AT)),
            ..Default::default()
        };
        let mut failing = Fake::default();
        assert!(matches!(
            resume_with(&mut failing, &mut log, exhausted_at(AT), AT),
            Step::Waiting { .. }
        ));
        assert!(failing.redeemed.is_empty() && log.pending.is_some());
        // Unchanged, the same key and credit are sent again.
        let (sent, _, fake) = retry(cache(100.0, Some(6), vec![credit("c6", None)]));
        assert!(matches!(sent, Step::Reset { .. }));
        assert_eq!(fake.redeemed[0].1, "synthetic-key-1");
        assert_eq!(fake.redeemed[0].2, "c6");
    }

    #[test]
    fn only_codex_reset_off_clears_the_codex_halt_and_records_a_dropped_key() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let halted = ResetLog {
            pending: Some(pending(1, AT)),
            halted: Some("synthetic".into()),
            ..Default::default()
        };
        store::json_write(&log_path(&store), &halted).unwrap();
        let mut claude = Auto::default();
        // Claude: off is accepted and leaves the Codex log alone; others refuse.
        set_mode(&store, Provider::Claude, &mut claude, AutoReset::Off).unwrap();
        for mode in [AutoReset::DryRun, AutoReset::On] {
            assert!(set_mode(&store, Provider::Claude, &mut claude, mode).is_err());
        }
        assert_eq!(claude.auto_reset, AutoReset::Off);
        assert_eq!(load(&store).unwrap(), halted);
        // Codex dry-run and on keep the halt and the key.
        let mut codex = Auto::default();
        for mode in [AutoReset::DryRun, AutoReset::On] {
            set_mode(&store, Provider::Codex, &mut codex, mode).unwrap();
            assert_eq!(load(&store).unwrap(), halted);
        }
        // Codex off clears the halt. The sent request is kept, paused, with
        // its key (audit F2), and journaled.
        set_mode(&store, Provider::Codex, &mut codex, AutoReset::Off).unwrap();
        let log = load(&store).unwrap();
        assert!(log.halted.is_none());
        let kept = log.pending.as_ref().unwrap();
        assert_eq!(kept.idempotency_key, "synthetic-key-1");
        assert!(kept.paused.is_some());
        let record = log.history.last().unwrap();
        assert_eq!(record.outcome, "paused");
        assert!(record.reason.contains("turned off"));
        assert!(log.cooldown_until().is_some());
        assert!(log.skipped("six", AT + DAY));
        // Off again changes nothing more.
        let before = load(&store).unwrap();
        set_mode(&store, Provider::Codex, &mut codex, AutoReset::Off).unwrap();
        assert_eq!(load(&store).unwrap(), before);
    }

    #[test]
    fn a_second_tick_skips_while_another_holds_the_reset_lock() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let mut state = store.load().unwrap();
        state
            .auto
            .insert(Provider::Codex, settings(AutoReset::DryRun));
        store.save(&state).unwrap();
        let held = exclusive(&store).unwrap().expect("first holder");
        assert!(exclusive(&store).unwrap().is_none());
        assert_eq!(tick(&store, Provider::Codex).unwrap(), None);
        assert!(!log_path(&store).exists());
        drop(held);
        assert!(exclusive(&store).unwrap().is_some());
    }

    /// The flake behind this test's sibling above: a process forked while
    /// the lock is held (any test spawning a command) shares its open file
    /// until it execs, so a lock released only by closing stays held. A
    /// copy of the descriptor stands in for that child here.
    #[test]
    fn the_reset_lock_is_released_though_a_forked_child_shares_it() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let held = exclusive(&store).unwrap().expect("first holder");
        let inherited = held.0.try_clone().unwrap();
        drop(held);
        assert!(exclusive(&store).unwrap().is_some());
        drop(inherited);
    }

    #[test]
    fn the_journal_rebuilds_an_unresolved_redemption_and_skips_a_torn_line() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let intent = Event::Intent {
            at: AT,
            pending: pending(0, AT),
        };
        append(&store, &intent).unwrap();
        append(
            &store,
            &Event::Attempt {
                at: AT,
                key: "synthetic-key-1".into(),
                n: 1,
            },
        )
        .unwrap();
        // A crash mid-write leaves a torn last line; the snapshot never got
        // written at all.
        let mut journal = std::fs::OpenOptions::new()
            .append(true)
            .open(journal_path(&store))
            .unwrap();
        std::io::Write::write_all(&mut journal, br#"{"event":"outcome","at":1,"ke"#).unwrap();
        let log = load(&store).unwrap();
        let rebuilt = log.pending.unwrap();
        assert_eq!(
            (rebuilt.idempotency_key.as_str(), rebuilt.attempts),
            ("synthetic-key-1", 1)
        );
        assert_eq!(rebuilt.last_attempt_at, Some(AT));
        // Mode off pauses it (sent once), and the pause survives a reload.
        let mut codex = settings(AutoReset::On);
        set_mode(&store, Provider::Codex, &mut codex, AutoReset::Off).unwrap();
        let paused = load(&store).unwrap().pending.unwrap();
        assert!(paused.paused.is_some());
        // `reset retry` resumes it with the same key; `reset dismiss` ends it.
        assert_eq!(
            settle_paused(&store, false).unwrap().as_deref(),
            Some("six")
        );
        let resumed = load(&store).unwrap().pending.unwrap();
        assert!(resumed.paused.is_none());
        assert_eq!(resumed.idempotency_key, "synthetic-key-1");
        assert_eq!(settle_paused(&store, true).unwrap().as_deref(), Some("six"));
        let log = load(&store).unwrap();
        assert!(log.pending.is_none());
        assert_eq!(log.history.last().unwrap().outcome, "dismissed");
        // The journal is append-only: every event is still there.
        let text = std::fs::read_to_string(journal_path(&store)).unwrap();
        for kind in ["intent", "attempt", "paused", "resumed", "dismissed"] {
            assert!(text.contains(&format!(r#""event":"{kind}""#)), "{kind}");
        }
    }

    /// A lost reply reconciled later is stamped when it was sent, earlier
    /// than the records written since (its failed attempt, its pause). A
    /// crash between the journal and the snapshot must still leave that
    /// ending in the rebuilt history: the snapshot's own pending shows it
    /// never saw it.
    #[test]
    fn a_reconciled_ending_stamped_before_later_records_survives_a_lost_save() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let mut paused = pending(1, AT);
        paused.last_attempt_at = Some(AT);
        paused.paused = Some("no answer".into());
        append(
            &store,
            &Event::Intent {
                at: AT,
                pending: pending(0, AT),
            },
        )
        .unwrap();
        append(
            &store,
            &Event::Attempt {
                at: AT,
                key: "synthetic-key-1".into(),
                n: 1,
            },
        )
        .unwrap();
        let record = |at: u64, outcome: &str| Record {
            at,
            label: "six".into(),
            outcome: outcome.into(),
            weekly_resets_at: None,
            reason: "synthetic".into(),
            pre: None,
            post: None,
        };
        let snapshot = ResetLog {
            pending: Some(paused),
            history: vec![record(AT + 30, "failed"), record(AT + 600, "paused")],
            ..Default::default()
        };
        store::json_write(&log_path(&store), &snapshot).unwrap();
        // `reset retry` reconciles it (stamped at its attempt), and the
        // process dies before the snapshot is saved.
        append(
            &store,
            &Event::Outcome {
                at: AT,
                key: "synthetic-key-1".into(),
                outcome: "reconciled".into(),
            },
        )
        .unwrap();
        let log = load(&store).unwrap();
        assert!(log.pending.is_none());
        assert!(
            log.history
                .iter()
                .any(|r| r.outcome == "reconciled" && r.at == AT),
            "{:?}",
            log.history
        );
        assert_eq!(log.cooldown_until(), Some(AT + COOLDOWN));
        // An old ending the snapshot already moved past stays out.
        let older = ResetLog {
            history: vec![record(AT + 600, "paused")],
            ..Default::default()
        };
        store::json_write(&log_path(&store), &older).unwrap();
        let log = load(&store).unwrap();
        assert!(!log.history.iter().any(|r| r.outcome == "reconciled"));
    }

    /// The journal's later attempt wins over the snapshot's older stamp.
    #[test]
    fn load_takes_the_journals_last_attempt_time() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        append(
            &store,
            &Event::Intent {
                at: AT,
                pending: pending(0, AT),
            },
        )
        .unwrap();
        for (n, at) in [(1, AT), (2, AT + 900)] {
            append(
                &store,
                &Event::Attempt {
                    at,
                    key: "synthetic-key-1".into(),
                    n,
                },
            )
            .unwrap();
        }
        let mut saved = pending(1, AT);
        saved.last_attempt_at = Some(AT);
        let snapshot = ResetLog {
            pending: Some(saved),
            ..Default::default()
        };
        store::json_write(&log_path(&store), &snapshot).unwrap();
        let rebuilt = load(&store).unwrap().pending.unwrap();
        assert_eq!(
            (rebuilt.attempts, rebuilt.last_attempt_at),
            (2, Some(AT + 900))
        );
    }

    /// Port's own wait for the clock is capped: a wall clock stepped back
    /// never holds the reset lock past WAIT_PAST_CAP.
    #[test]
    fn the_default_wait_past_a_second_is_capped() {
        struct Plain;
        impl Port for Plain {
            fn refresh(&mut self, _: &Account) -> Result<Cached> {
                unreachable!()
            }
            fn redeem(&mut self, _: &Account, _: &str, _: &str) -> Result<Value> {
                unreachable!()
            }
            fn save(&mut self, _: &ResetLog) -> Result<()> {
                unreachable!()
            }
            fn new_key(&mut self) -> Result<String> {
                unreachable!()
            }
            fn journal(&mut self, _: &Event) -> Result<()> {
                unreachable!()
            }
            fn mode(&mut self) -> Result<AutoReset> {
                unreachable!()
            }
        }
        assert!(WAIT_PAST_CAP <= Duration::from_secs(5));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            Plain.wait_past(crate::now() + 3600);
            let _ = tx.send(started.elapsed());
        });
        let waited = rx
            .recv_timeout(WAIT_PAST_CAP + Duration::from_secs(3))
            .expect("wait_past outlived its cap");
        assert!(waited >= WAIT_PAST_CAP, "{waited:?}");
    }

    /// `reset dismiss` also ends a reset still being verified (nothing
    /// else does with resets off), journaled so a reload doesn't verify it
    /// again; `reset retry` has nothing to resend there.
    #[test]
    fn dismiss_ends_a_reset_being_verified() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        append(
            &store,
            &Event::Intent {
                at: AT,
                pending: pending(0, AT),
            },
        )
        .unwrap();
        append(
            &store,
            &Event::Outcome {
                at: AT,
                key: "synthetic-key-1".into(),
                outcome: "reset".into(),
            },
        )
        .unwrap();
        let verifying = ResetLog {
            verifying: Some(Verifying {
                label: "six".into(),
                key: "synthetic-key-1".into(),
                next_at: AT + 60,
                tries: 1,
                until: AT + 6 * DAY,
                since: AT,
            }),
            ..Default::default()
        };
        store::json_write(&log_path(&store), &verifying).unwrap();
        assert!(load(&store).unwrap().verifying.is_some());
        assert_eq!(settle_paused(&store, false).unwrap(), None);
        assert!(load(&store).unwrap().verifying.is_some());
        assert_eq!(settle_paused(&store, true).unwrap().as_deref(), Some("six"));
        assert!(load(&store).unwrap().verifying.is_none());
        let text = std::fs::read_to_string(journal_path(&store)).unwrap();
        assert!(text.contains(r#""event":"unverified""#), "{text}");
        assert_eq!(settle_paused(&store, true).unwrap(), None);
    }

    #[test]
    fn an_event_after_a_torn_tail_starts_its_own_line() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        std::fs::write(journal_path(&store), br#"{"event":"attempt","at":1,"ke"#).unwrap();
        append(
            &store,
            &Event::Intent {
                at: AT,
                pending: pending(0, AT),
            },
        )
        .unwrap();
        let rebuilt = load(&store).unwrap().pending.expect("the intent survives");
        assert_eq!(rebuilt.idempotency_key, "synthetic-key-1");
    }

    #[test]
    fn an_outcome_journaled_before_a_lost_snapshot_save_is_rebuilt() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        // The snapshot still shows the request pending; the journal has its
        // outcome (the crash came between the two writes).
        store::json_write(
            &log_path(&store),
            &ResetLog {
                pending: Some(pending(1, AT)),
                ..Default::default()
            },
        )
        .unwrap();
        for event in [
            Event::Intent {
                at: AT,
                pending: pending(0, AT),
            },
            Event::Attempt {
                at: AT,
                key: "synthetic-key-1".into(),
                n: 1,
            },
            Event::Outcome {
                at: AT + 5,
                key: "synthetic-key-1".into(),
                outcome: "reset".into(),
            },
        ] {
            append(&store, &event).unwrap();
        }
        let log = load(&store).unwrap();
        assert!(log.pending.is_none());
        let record = log.history.last().unwrap();
        assert_eq!(
            (record.label.as_str(), record.outcome.as_str()),
            ("six", "reset")
        );
        assert_eq!(log.cooldown_until(), Some(AT + 5 + COOLDOWN));
        assert_eq!(redeemed(&store).get("six"), Some(&(AT + 5)));
    }

    #[test]
    fn outcomes_are_rebuilt_without_a_snapshot_or_with_an_older_one() {
        let journal = |store: &Store, at: u64, key: &str| {
            let mut intent = pending(0, at);
            intent.idempotency_key = key.into();
            for event in [
                Event::Intent {
                    at,
                    pending: intent,
                },
                Event::Attempt {
                    at,
                    key: key.into(),
                    n: 1,
                },
                Event::Outcome {
                    at: at + 1,
                    key: key.into(),
                    outcome: "reset".into(),
                },
            ] {
                append(store, &event).unwrap();
            }
        };
        // No snapshot at all.
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        journal(&store, AT, "synthetic-key-1");
        let log = load(&store).unwrap();
        assert_eq!(log.history.last().unwrap().outcome, "reset");
        assert_eq!(log.cooldown_until(), Some(AT + 1 + COOLDOWN));
        assert!(redeemed(&store).contains_key("six"));
        // An older snapshot with no pending, written before a later outcome.
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        journal(&store, AT, "synthetic-key-1");
        store::json_write(&log_path(&store), &load(&store).unwrap()).unwrap();
        journal(&store, AT + 2 * DAY, "synthetic-key-2");
        let log = load(&store).unwrap();
        let resets: Vec<_> = log
            .history
            .iter()
            .filter(|r| r.outcome == "reset")
            .map(|r| r.at)
            .collect();
        assert_eq!(
            resets,
            [AT + 1, AT + 2 * DAY + 1],
            "each once, the newer rebuilt"
        );
        assert_eq!(redeemed(&store).get("six"), Some(&(AT + 2 * DAY + 1)));
    }

    #[test]
    fn a_money_refusal_journaled_before_a_lost_save_keeps_the_halt() {
        // A refused response journals its halt before anything else.
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            responses: vec![Ok(serde_json::json!({
                "outcome": "reset",
                "message": "Buy credits to continue"
            }))],
            ..Default::default()
        };
        let mut log = ResetLog::default();
        run(&mut fake, AutoReset::On, &mut log, AT);
        let kinds: Vec<_> = fake
            .journal
            .iter()
            .map(|e| {
                serde_json::to_value(e).unwrap()["event"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(kinds, ["intent", "attempt", "halted", "outcome"]);
        // Replayed after a lost save, the halt holds; `reset off` clears it.
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        for event in [
            Event::Intent {
                at: AT,
                pending: pending(0, AT),
            },
            Event::Halted {
                at: AT,
                why: "synthetic money".into(),
            },
            Event::Attempt {
                at: AT,
                key: "synthetic-key-1".into(),
                n: 1,
            },
            Event::Outcome {
                at: AT,
                key: "synthetic-key-1".into(),
                outcome: "refused-response".into(),
            },
        ] {
            append(&store, &event).unwrap();
        }
        let log = load(&store).unwrap();
        assert!(log.halted.is_some());
        assert_eq!(log.history.last().unwrap().outcome, "refused-response");
        let mut off = settings(AutoReset::On);
        {
            let _lock = store.lock().unwrap();
            set_mode(&store, Provider::Codex, &mut off, AutoReset::Off).unwrap();
        }
        assert!(
            load(&store).unwrap().halted.is_none(),
            "reset off clears it"
        );
    }

    #[test]
    fn a_redemption_journals_recovered_only_after_a_fresh_usable_read() {
        let kinds = |fake: &Fake| -> Vec<String> {
            fake.journal
                .iter()
                .map(|e| {
                    serde_json::to_value(e).unwrap()["event"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect()
        };
        // Two failed post-reads, then a usable one, within the tick.
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            after: Some(cache(0.0, Some(7), vec![])),
            responses: vec![Ok(serde_json::json!({"outcome": "reset"}))],
            failing_reads: 2,
            ..Default::default()
        };
        let mut log = ResetLog::default();
        run(&mut fake, AutoReset::On, &mut log, AT);
        assert_eq!(kinds(&fake), ["intent", "attempt", "outcome", "recovered"]);
        assert_eq!(fake.pauses, VERIFY_PAUSES);
        // Each re-read after a pause may read again: its last read is as old
        // as the pause.
        let rereads: Vec<_> = VERIFY_PAUSES
            .iter()
            .map(|&p| ("six".to_owned(), p))
            .collect();
        assert_eq!(fake.rereads, rereads);
        assert!(log.verifying.is_none());
        // Every read in the tick fails: no Recovered; later ticks re-read on
        // a short backoff and journal it then, with no second redeem.
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            after: Some(cache(0.0, Some(7), vec![])),
            responses: vec![Ok(serde_json::json!({"outcome": "reset"}))],
            failing_reads: 4,
            ..Default::default()
        };
        let mut log = ResetLog::default();
        run(&mut fake, AutoReset::On, &mut log, AT);
        assert_eq!(kinds(&fake), ["intent", "attempt", "outcome"]);
        let next = log.verifying.as_ref().expect("still verifying").next_at;
        assert!(next <= AT + VERIFY_BACKOFF, "{next}");
        // Too early: nothing read. Then the backoff's read fails once more,
        // and the next one lands.
        run(&mut fake, AutoReset::On, &mut log, next - 1);
        assert_eq!(kinds(&fake).len(), 3);
        run(&mut fake, AutoReset::On, &mut log, next);
        assert_eq!(kinds(&fake).len(), 3);
        let next = log.verifying.as_ref().unwrap().next_at;
        run(&mut fake, AutoReset::On, &mut log, next);
        assert_eq!(kinds(&fake), ["intent", "attempt", "outcome", "recovered"]);
        assert!(log.verifying.is_none());
        assert_eq!(fake.redeemed.len(), 1, "never a second spend");
        // A reading that never comes back usable: re-reads stop after
        // VERIFY_TRIES ticks with Unverified, still with one redeem.
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            after: Some(cache(100.0, Some(6), vec![])),
            responses: vec![Ok(serde_json::json!({"outcome": "reset"}))],
            ..Default::default()
        };
        let mut log = ResetLog::default();
        run(&mut fake, AutoReset::On, &mut log, AT);
        let mut ticks = 0;
        while let Some(v) = log.verifying.clone() {
            ticks += 1;
            assert!(ticks <= VERIFY_TRIES, "never gives up");
            run(&mut fake, AutoReset::On, &mut log, v.next_at);
        }
        assert_eq!(kinds(&fake).last().unwrap(), "unverified");
        assert_eq!(fake.redeemed.len(), 1);
        // Its account removed: ended with Unverified, not just cleared.
        let mut fake = Fake::default();
        let mut log = ResetLog {
            verifying: Some(Verifying {
                label: "gone".into(),
                key: "synthetic-key-9".into(),
                next_at: AT,
                tries: 0,
                until: AT + DAY,
                since: AT,
            }),
            ..Default::default()
        };
        run(&mut fake, AutoReset::On, &mut log, AT);
        assert!(log.verifying.is_none());
        assert!(
            matches!(fake.journal.as_slice(), [Event::Unverified { key, .. }] if key == "synthetic-key-9"),
            "{:?}",
            fake.journal
        );
    }

    /// Steps every 15 minutes for `hours` over `entries`, with every read
    /// after a redeem showing `after`. Each reading is re-stamped as taken
    /// at the step, its 5-hour window still an hour from resetting.
    fn steps_over(fake: &mut Fake, log: &mut ResetLog, entries: &[(Account, Cached)], hours: u64) {
        let restamp = |c: &mut Cached, at: u64| {
            c.fetched_at = at;
            c.usage.windows[0].resets_at = Some(at + 3600);
        };
        let mut at = AT;
        while at < AT + hours * 3600 {
            fake.clock = Some(at);
            for c in [&mut fake.before, &mut fake.after].into_iter().flatten() {
                restamp(c, at);
            }
            let mut now = entries.to_vec();
            for (_, c) in &mut now {
                restamp(c, at);
            }
            step(
                fake,
                Provider::Codex,
                &settings(AutoReset::On),
                now,
                log,
                false,
                at,
            )
            .unwrap();
            fake.pauses.clear();
            at += 900;
        }
    }

    #[test]
    fn a_reset_that_never_restores_quota_is_not_followed_by_another() {
        // Two credits on one account, and every read after the redeem still
        // shows it exhausted: one redeem, never a credit an hour.
        let six = cache(
            100.0,
            Some(6),
            vec![credit("c6a", None), credit("c6b", None)],
        );
        let mut fake = Fake {
            before: Some(six.clone()),
            after: Some(cache(100.0, Some(6), vec![credit("c6b", None)])),
            responses: vec![
                Ok(serde_json::json!({"outcome": "reset"})),
                Ok(serde_json::json!({"outcome": "reset"})),
            ],
            ..Default::default()
        };
        let mut log = ResetLog::default();
        steps_over(&mut fake, &mut log, &[(codex("six"), six)], 48);
        assert_eq!(fake.redeemed.len(), 1, "{:?}", fake.redeemed);
        assert!(log.skipped("six", AT + 2 * DAY));
        let last = serde_json::to_value(fake.journal.last().unwrap()).unwrap();
        assert_eq!(last["event"], "unverified");
        assert_eq!(log.unverified_streak, 1);
        assert!(log.halted.is_none(), "one is not yet a halt");
    }

    /// The read right before a spend can hand back an older reading (its
    /// usage lock timed out under a slow concurrent read). One older than
    /// PRE_SPEND_MAX_AGE never decides a spend: it holds, nothing sent.
    #[test]
    fn a_stale_reading_before_a_spend_holds() {
        for (lag, spends) in [(PRE_SPEND_MAX_AGE, 1), (PRE_SPEND_MAX_AGE + 1, 0)] {
            let mut fake = Fake {
                before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
                after: Some(cache(0.0, Some(7), vec![])),
                responses: vec![Ok(serde_json::json!({"outcome": "reset"}))],
                lag,
                ..Default::default()
            };
            let mut log = ResetLog::default();
            let step = run(&mut fake, AutoReset::On, &mut log, AT);
            assert_eq!(fake.redeemed.len(), spends, "lag {lag}: {step:?}");
            if spends == 0 {
                assert!(
                    matches!(
                        step,
                        Step::Held {
                            hold: Hold::UsageUnknown { .. }
                        }
                    ),
                    "{step:?}"
                );
            }
        }
    }

    #[test]
    fn a_redemption_is_stamped_when_its_request_returns() {
        // The request takes three seconds: the outcome, the record and the
        // post-reset reads all count from its return, not the tick's start.
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            after: Some(cache(0.0, Some(7), vec![])),
            responses: vec![Ok(serde_json::json!({"outcome": "reset"}))],
            redeem_secs: 3,
            ..Default::default()
        };
        let mut log = ResetLog::default();
        run(&mut fake, AutoReset::On, &mut log, AT);
        let outcome_at = fake.journal.iter().find_map(|e| match e {
            Event::Outcome { at, .. } => Some(*at),
            _ => None,
        });
        assert_eq!(outcome_at, Some(AT + 3));
        assert_eq!(log.history.last().unwrap().at, AT + 3);
        assert_eq!(fake.waited_past, [AT + 3]);
        // The confirming read takes a reading up to 10 s old as it is (a
        // fresh one is reused, not fetched again); the first read after the
        // spend needs one newer than the request's return, not the tick.
        assert_eq!(fake.sinces, [AT - PRE_SPEND_MAX_AGE, AT + 3]);
    }

    #[test]
    fn the_wait_past_a_redemption_is_capped() {
        // The clock passes the second: the wait ends there.
        let mut ticks = [AT, AT, AT + 1].into_iter();
        let start = std::time::Instant::now();
        wait_until_past(|| ticks.next().unwrap(), AT, Duration::from_secs(60));
        assert!(start.elapsed() < Duration::from_secs(5));
        // A wall clock stepped back never passes it: the cap ends the wait.
        let start = std::time::Instant::now();
        wait_until_past(|| AT - 3600, AT, Duration::from_millis(200));
        let waited = start.elapsed();
        assert!(waited >= Duration::from_millis(200), "{waited:?}");
        assert!(waited < Duration::from_secs(5), "{waited:?}");
    }

    #[test]
    fn a_lost_reply_is_stamped_when_its_last_attempt_was_sent() {
        // The request goes out at AT and its reply is lost: the pending
        // redemption keeps when it was sent.
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            ..Default::default()
        };
        let mut log = ResetLog::default();
        run(&mut fake, AutoReset::On, &mut log, AT);
        assert_eq!(fake.redeemed.len(), 1);
        assert_eq!(log.pending.as_ref().unwrap().last_attempt_at, Some(AT));
        // `reset retry` ten minutes later finds quota back: reconciled, stamped
        // when that attempt was sent, not when this tick noticed it.
        let later = AT + 600;
        // A stamp past the tick (a clock stepped back since) is capped at it.
        for (sent, stamp) in [(Some(AT), AT), (None, later), (Some(later + 60), later)] {
            let mut reconciling = pending(1, AT);
            reconciling.reconcile = true;
            reconciling.last_attempt_at = sent;
            let mut log = ResetLog {
                pending: Some(reconciling),
                ..Default::default()
            };
            let mut fake = Fake {
                before: Some(cache(0.0, Some(6), vec![])),
                clock: Some(later),
                ..Default::default()
            };
            let settled = step(
                &mut fake,
                Provider::Codex,
                &settings(AutoReset::On),
                exhausted_at(later),
                &mut log,
                false,
                later,
            )
            .unwrap();
            assert!(
                matches!(&settled, Step::Reset { outcome, .. } if outcome == "reconciled"),
                "{settled:?}"
            );
            assert!(fake.redeemed.is_empty());
            assert!(
                matches!(fake.journal.as_slice(), [Event::Outcome { at, .. }] if *at == stamp),
                "{sent:?}: {:?}",
                fake.journal
            );
            assert_eq!(log.history.last().unwrap().at, stamp, "{sent:?}");
        }
    }

    #[test]
    fn a_reset_that_restores_quota_later_clears_its_skip_and_the_count() {
        // One earlier reset never restored quota: its account is skipped and
        // the count is one.
        let mut log = ResetLog {
            unverified_streak: 1,
            ..Default::default()
        };
        log.skip("one", AT + 2 * DAY);
        // Every read in the redeeming step still shows the account
        // exhausted; the next step's read shows room.
        let still = cache(100.0, Some(6), vec![]);
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            after_reads: vec![still.clone(), still.clone(), still],
            after: Some(cache(0.0, Some(7), vec![])),
            responses: vec![Ok(serde_json::json!({"outcome": "reset"}))],
            ..Default::default()
        };
        run(&mut fake, AutoReset::On, &mut log, AT);
        assert_eq!(fake.redeemed.len(), 1);
        assert!(log.verifying.is_some());
        assert!(log.skipped("six", AT + DAY), "skipped while unverified");
        assert_eq!(log.unverified_streak, 1);
        let next = log.verifying.as_ref().unwrap().next_at;
        run(&mut fake, AutoReset::On, &mut log, next);
        assert!(
            matches!(fake.journal.last(), Some(Event::Recovered { label, .. }) if label == "six"),
            "{:?}",
            fake.journal.last()
        );
        assert!(log.verifying.is_none());
        assert_eq!(log.unverified_streak, 0, "a recovery resets the count");
        assert!(!log.skipped("six", AT + DAY), "its skip is lifted");
        assert!(log.skipped("one", AT + DAY), "another account's stays");
        assert_eq!(fake.redeemed.len(), 1);
    }

    #[test]
    fn two_resets_in_a_row_that_never_restore_quota_halt_resets() {
        // Every account stays exhausted after its reset: the farthest one,
        // then (its account skipped) the next; then resets halt.
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c", None)])),
            after: Some(cache(100.0, Some(6), vec![credit("c", None)])),
            responses: (0..3)
                .map(|_| Ok(serde_json::json!({"outcome": "reset"})))
                .collect(),
            ..Default::default()
        };
        let mut log = ResetLog::default();
        steps_over(&mut fake, &mut log, &exhausted(), 48);
        let redeemed: Vec<&str> = fake.redeemed.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(redeemed, ["six", "three"]);
        assert_eq!(log.unverified_streak, 2);
        assert!(
            log.halted
                .as_deref()
                .is_some_and(|w| w.contains("never restored"))
        );
        assert!(
            fake.journal
                .iter()
                .any(|e| matches!(e, Event::Halted { .. }))
        );
        // `reset off` clears the halt and the count.
        let (changed, _) = log.turn_off(AT + 3 * DAY);
        assert!(changed);
        assert_eq!(log.unverified_streak, 0);
    }

    #[test]
    fn a_lost_snapshot_keeps_the_skip_and_the_count_of_unverified_resets() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let now = crate::now();
        for (n, label) in [(1, "six"), (2, "three")] {
            let mut intent = pending(0, now);
            intent.label = label.into();
            intent.weekly_resets_at = now + 6 * DAY;
            let key = format!("synthetic-key-{n}");
            intent.idempotency_key = key.clone();
            for event in [
                Event::Intent {
                    at: now,
                    pending: intent,
                },
                Event::Outcome {
                    at: now,
                    key: key.clone(),
                    outcome: "reset".into(),
                },
                Event::Unverified {
                    at: now,
                    key,
                    why: "no usable reading".into(),
                },
            ] {
                append(&store, &event).unwrap();
            }
            let log = load(&store).unwrap();
            assert!(log.skipped(label, now + DAY), "{label}");
            assert_eq!(log.unverified_streak, n);
        }
        // A later Recovered resets the count and lifts that account's skip.
        append(
            &store,
            &Event::Recovered {
                at: now,
                key: "synthetic-key-2".into(),
                label: "three".into(),
            },
        )
        .unwrap();
        let log = load(&store).unwrap();
        assert_eq!(log.unverified_streak, 0);
        assert!(!log.skipped("three", now + DAY));
        assert!(log.skipped("six", now + DAY));
        // An account removed mid-verification is not a failed reset.
        append(
            &store,
            &Event::Unverified {
                at: now,
                key: "synthetic-key-1".into(),
                why: ACCOUNT_REMOVED.into(),
            },
        )
        .unwrap();
        assert_eq!(load(&store).unwrap().unverified_streak, 0);
    }

    #[test]
    fn a_crash_before_the_post_reset_read_resumes_verifying() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let now = crate::now();
        let mut intent = pending(0, now);
        intent.weekly_resets_at = now + 6 * DAY;
        let key = "synthetic-key-1".to_owned();
        for event in [
            Event::Intent {
                at: now,
                pending: intent,
            },
            Event::Attempt {
                at: now,
                key: key.clone(),
                n: 1,
            },
            Event::Outcome {
                at: now,
                key: key.clone(),
                outcome: "reset".into(),
            },
        ] {
            append(&store, &event).unwrap();
        }
        let v = load(&store)
            .unwrap()
            .verifying
            .expect("verification resumes");
        assert_eq!((v.label.as_str(), v.next_at), ("six", 0));
        // Resets off: no tick would run it, so the usual interval.
        assert_eq!(verify_due(&store, Provider::Codex), None);
        assert_eq!(
            monitor_wait(&store, Provider::Codex, now),
            store.poll_interval_seconds()
        );
        {
            let _lock = store.lock().unwrap();
            let mut state = store.load().unwrap();
            state.auto.entry(Provider::Codex).or_default().auto_reset = AutoReset::DryRun;
            store.save(&state).unwrap();
        }
        assert_eq!(verify_due(&store, Provider::Codex), Some(0));
        assert_eq!(monitor_wait(&store, Provider::Codex, now), 1);
        assert_eq!(
            monitor_wait(&store, Provider::Claude, now),
            store.poll_interval_seconds()
        );
        // A follower doesn't run it either.
        let coordination = store.root.join("coordination.json");
        store::json_write(
            &coordination,
            &serde_json::json!({"host": "synthetic-owner"}),
        )
        .unwrap();
        assert_eq!(
            monitor_wait(&store, Provider::Codex, now),
            store.poll_interval_seconds()
        );
        std::fs::remove_file(&coordination).unwrap();
        append(
            &store,
            &Event::Recovered {
                at: now,
                key,
                label: "six".into(),
            },
        )
        .unwrap();
        assert!(load(&store).unwrap().verifying.is_none());
        assert_eq!(
            monitor_wait(&store, Provider::Codex, now),
            store.poll_interval_seconds()
        );
    }

    #[test]
    fn a_removed_accounts_verification_ends_across_real_ticks() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        {
            let _lock = store.lock().unwrap();
            let mut state = store.load().unwrap();
            state.auto.entry(Provider::Codex).or_default().auto_reset = AutoReset::DryRun;
            store.save(&state).unwrap();
        }
        // A successful redemption for "six", an account no longer present.
        let now = crate::now();
        let mut intent = pending(0, now);
        intent.weekly_resets_at = now + 6 * DAY;
        let key = "synthetic-key-1".to_owned();
        for event in [
            Event::Intent {
                at: now,
                pending: intent,
            },
            Event::Attempt {
                at: now,
                key: key.clone(),
                n: 1,
            },
            Event::Outcome {
                at: now,
                key: key.clone(),
                outcome: "reset".into(),
            },
        ] {
            append(&store, &event).unwrap();
        }
        assert_eq!(monitor_wait(&store, Provider::Codex, now), 1);
        tick(&store, Provider::Codex).unwrap();
        tick(&store, Provider::Codex).unwrap();
        assert_eq!(verify_due(&store, Provider::Codex), None);
        assert_eq!(
            monitor_wait(&store, Provider::Codex, now),
            store.poll_interval_seconds()
        );
        let journal = std::fs::read_to_string(journal_path(&store)).unwrap();
        assert_eq!(journal.matches("\"unverified\"").count(), 1, "{journal}");
        assert!(journal.contains("account removed"));
    }

    #[test]
    fn a_durable_retry_survives_a_lost_snapshot_save() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let mut paused = pending(1, AT);
        paused.paused = Some("synthetic".into());
        store::json_write(
            &log_path(&store),
            &ResetLog {
                pending: Some(paused),
                ..Default::default()
            },
        )
        .unwrap();
        let key = "synthetic-key-1".to_owned();
        for event in [
            Event::Intent {
                at: AT,
                pending: pending(0, AT),
            },
            Event::Attempt {
                at: AT,
                key: key.clone(),
                n: 1,
            },
            Event::Paused {
                at: AT,
                key: key.clone(),
                why: "synthetic".into(),
            },
            Event::Resumed { at: AT + 1, key },
        ] {
            append(&store, &event).unwrap();
        }
        let rebuilt = load(&store).unwrap().pending.unwrap();
        assert!(rebuilt.paused.is_none() && rebuilt.reconcile);
    }

    #[test]
    fn a_retry_reconciles_a_lost_reply_or_resends_the_same_key() {
        let retry = |reading: Cached, at: u64, responses: Vec<Result<Value>>| {
            let mut reconciling = pending(1, AT);
            reconciling.reconcile = true;
            let mut log = ResetLog {
                pending: Some(reconciling),
                ..Default::default()
            };
            let mut fake = Fake {
                before: Some(reading),
                responses,
                clock: Some(at),
                ..Default::default()
            };
            let step = step(
                &mut fake,
                Provider::Codex,
                &settings(AutoReset::On),
                exhausted_at(at),
                &mut log,
                false,
                at,
            )
            .unwrap();
            (step, log, fake)
        };
        // Spent, reply lost: the account has usable quota again. Taken as
        // redeemed (cooldown, the "redeemed" signal); nothing is resent.
        let (settled, log, fake) = retry(cache(0.0, Some(6), vec![]), AT + 2, vec![]);
        assert!(
            matches!(&settled, Step::Reset { outcome, .. } if outcome == "reconciled"),
            "{settled:?}"
        );
        assert!(fake.redeemed.is_empty(), "no second send");
        assert!(log.pending.is_none());
        assert_eq!(log.history.last().unwrap().outcome, "reconciled");
        assert!(log.cooldown_until().is_some());
        assert!(
            matches!(fake.journal.as_slice(), [Event::Outcome { outcome, .. }] if outcome == "reconciled")
        );
        // Past its window, the reading is obsolete: no send, kept paused.
        let (held, log, fake) = retry(cache(100.0, Some(9), vec![]), AT + 7 * DAY, vec![]);
        assert!(matches!(held, Step::Paused { .. }), "{held:?}");
        assert!(fake.redeemed.is_empty());
        assert!(log.pending.is_some());
        // The pool still exhausted and the target freshly known: the same key
        // is resent; alreadyRedeemed confirms it, with no new key.
        let (resent, log, fake) = retry(
            cache(100.0, Some(6), vec![]),
            AT + 2,
            vec![Ok(serde_json::json!({"outcome": "alreadyRedeemed"}))],
        );
        assert!(matches!(resent, Step::Reset { .. }), "{resent:?}");
        assert_eq!(fake.redeemed.len(), 1);
        assert_eq!(fake.redeemed[0].1, "synthetic-key-1");
        assert_eq!(fake.keys, 0);
        assert_eq!(log.history.last().unwrap().outcome, "already-redeemed");
        // A resend passes the same checks as a new spend: an unknown target
        // reading, or another account with weekly room, keeps it paused
        // with its key, and nothing is sent.
        let mut unknown = cache(100.0, Some(9), vec![]);
        unknown.error = Some("http-500".into());
        let (held, log, fake) = retry(unknown, AT + 2, vec![]);
        assert!(matches!(held, Step::Paused { .. }), "{held:?}");
        assert!(fake.redeemed.is_empty());
        assert!(
            log.pending
                .as_ref()
                .is_some_and(|p| p.paused.is_some() && !p.reconcile)
        );
        let (held, log, fake) = {
            let mut reconciling = pending(1, AT);
            reconciling.reconcile = true;
            let mut log = ResetLog {
                pending: Some(reconciling),
                ..Default::default()
            };
            let mut entries = exhausted_at(AT + 2);
            entries[0].1.usage.windows[1].used_percent = 40.0;
            let mut fake = Fake {
                before: Some(cache(100.0, Some(6), vec![])),
                clock: Some(AT + 2),
                ..Default::default()
            };
            let step = step(
                &mut fake,
                Provider::Codex,
                &settings(AutoReset::On),
                entries,
                &mut log,
                false,
                AT + 2,
            )
            .unwrap();
            (step, log, fake)
        };
        assert!(
            matches!(&held, Step::Paused { why, .. } if why.contains("quota recovered")),
            "{held:?}"
        );
        assert!(fake.redeemed.is_empty());
        assert_eq!(
            log.pending.as_ref().unwrap().idempotency_key,
            "synthetic-key-1"
        );
        // A credit whose wording now mentions money halts: nothing sent.
        let mut money = credit("c6", None);
        money.title = Some("Purchase credits".into());
        let (halted, log, fake) = retry(
            cache(100.0, Some(6), vec![money]),
            AT + 2,
            vec![Ok(serde_json::json!({"outcome": "reset"}))],
        );
        assert!(
            matches!(halted, Step::Refused { halted: true, .. }),
            "{halted:?}"
        );
        assert!(fake.redeemed.is_empty());
        assert!(log.halted.is_some());
        assert!(
            fake.journal
                .iter()
                .any(|e| matches!(e, Event::Halted { .. }))
        );
        // An expired credit: paused again, key kept, nothing sent.
        let (held, log, fake) = retry(
            cache(100.0, Some(6), vec![credit("c6", Some(AT))]),
            AT + 2,
            vec![Ok(serde_json::json!({"outcome": "reset"}))],
        );
        assert!(matches!(held, Step::Paused { .. }), "{held:?}");
        assert!(fake.redeemed.is_empty());
        assert!(log.pending.is_some());
        // Without the retry, the same state stays paused-unresolved: no send.
        let mut paused = pending(1, AT);
        paused.paused = Some("synthetic".into());
        let mut log = ResetLog {
            pending: Some(paused),
            ..Default::default()
        };
        let mut fake = Fake::default();
        let held = run(&mut fake, AutoReset::On, &mut log, AT);
        assert!(matches!(
            held,
            Step::Held {
                hold: Hold::Unresolved { .. }
            }
        ));
        assert!(fake.redeemed.is_empty());
    }

    #[test]
    fn a_mode_change_waits_for_a_running_tick_and_a_send_rechecks_the_mode() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let held = exclusive(&store)
            .unwrap()
            .expect("a tick holds the reset lock");
        let root = store.root.clone();
        let started = std::time::Instant::now();
        let change = std::thread::spawn(move || {
            let store = Store::open(root).unwrap();
            change_lock(&store).map(|_| started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(400));
        drop(held);
        let waited = change.join().unwrap().unwrap();
        assert!(waited >= Duration::from_millis(400), "{waited:?}");
        // A tick that began in `on` sends nothing once `dry-run` is stored.
        let mut fake = Fake {
            before: Some(cache(100.0, Some(6), vec![credit("c6", None)])),
            responses: vec![Ok(serde_json::json!({"outcome": "reset"}))],
            stored_mode: Some(AutoReset::DryRun),
            ..Default::default()
        };
        let mut log = ResetLog::default();
        let step = run(&mut fake, AutoReset::On, &mut log, AT);
        assert!(matches!(step, Step::Waiting { .. }), "{step:?}");
        assert!(fake.redeemed.is_empty());
        // The intent stays journaled, unsent, for the next tick.
        assert!(matches!(fake.journal.as_slice(), [Event::Intent { .. }]));
    }

    #[test]
    fn the_log_is_capped_and_old_state_loads() {
        let mut log = ResetLog::default();
        for i in 0..(HISTORY as u64 + 7) {
            log.push(Record {
                at: i,
                label: "a".into(),
                outcome: "dry-run".into(),
                weekly_resets_at: None,
                reason: String::new(),
                pre: None,
                post: None,
            });
        }
        assert_eq!(log.history.len(), HISTORY);
        assert_eq!(log.history[0].at, 7);
        let empty: ResetLog = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, ResetLog::default());
        let old: Auto =
            serde_json::from_str(r#"{"enabled":true,"threshold":90,"last_switch":0}"#).unwrap();
        assert_eq!(old.auto_reset, AutoReset::Off);
    }
}
