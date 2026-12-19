//! The weekly-window keeper's rule.
//!
//! Some kinds start an account's weekly window only on its first request
//! after the previous one ended; an account nobody used then has no
//! countdown at all. The keeper (an aswapd action, off by default) sends
//! one minimal prompt, once a day, to each such account and to no other:
//! only when the kind's keeper window has no reset ahead. One check per
//! identity (aliases count once) per UTC day, at least [`MIN_GAP`] apart,
//! taken before anything is read or sent, so a crash or a failure waits
//! for the next day.
//!
//! [`decide`] plans a run, [`after_probe`] judges the fresh read before a
//! prompt, and [`after_send`] judges the prompt. The action drives the TUI
//! between them.
use crate::{
    account::{Account, AccountId, IdentityHash},
    time::utc_day,
    usage::{Cached, ReadError, Usage},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The least time between two checks of one identity, on top of the UTC
/// day: a check late one day and early the next is still too soon.
pub const MIN_GAP: u64 = 20 * 3600;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    Off,
    /// Read and log what would be sent; never send.
    DryRun,
    On,
}

/// The keeper's settings for one kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub mode: Mode,
    /// The window the keeper starts (the manifest's `actions.keeper.window`).
    pub window: String,
}

/// One account as the keeper sees it.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub account: Account,
    /// Live runs on the account (a running session runs its window too).
    pub sessions: usize,
    /// The account's usage reads are backing off.
    pub backing_off: bool,
    /// The stored reading, as it is.
    pub cached: Cached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// The window runs; nothing to do.
    WindowActive,
    /// Dry run: no window, and `on` would have sent.
    WouldSend,
    /// The prompt went through and a window started.
    Sent,
    /// The prompt failed.
    SendFailed,
    /// The prompt hit its deadline.
    Timeout,
    /// The prompt could not be started.
    StartFailed,
    /// The provider's text mentioned money; the keeper halts.
    Refused,
    /// The account's login is gone.
    NeedsLogin,
    /// The read before the prompt failed.
    ProbeFailed,
    /// The reading has no keeper window.
    NoWindow,
    /// A session runs on the account (or an alias).
    InUse,
    Backoff,
    /// A usage limit holds the account.
    Limited,
    /// An earlier prompt went through but started no window: no more
    /// prompts to this account until the keeper is turned off.
    NoWindowAfterSend,
    /// The prompt went through, but the read after it failed: whether a
    /// window started is unknown until the next check.
    Unverified,
}

/// Why an account is not checked in this run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "skip", rename_all = "kebab-case")]
pub enum Skip {
    /// Its login names no identity: never sent to.
    IdentityUnknown,
    /// Another account of the same identity is checked instead.
    AliasOf {
        account: AccountId,
    },
    CheckedToday,
    /// Checked less than [`MIN_GAP`] ago.
    TooSoon,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Step {
    Skip(Skip),
    /// Decided from the stored reading alone.
    Done(Outcome),
    /// Read the account's usage now, then [`after_probe`].
    Probe,
}

/// One account's part of a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub account: AccountId,
    pub step: Step,
}

/// What a run does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "plan", rename_all = "kebab-case")]
pub enum Plan {
    Off,
    Halted,
    /// Items in identity order; aliases and unknown identities included.
    Check {
        items: Vec<Item>,
    },
}

/// One identity's state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    /// The UTC day number of the last check.
    pub day: Option<u64>,
    /// When it was last checked.
    pub last_at: Option<u64>,
    pub last: Option<Outcome>,
    /// A prompt went through and started no window.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub gave_up: bool,
}

/// The keeper's state across runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ledger {
    pub identities: BTreeMap<IdentityHash, Entry>,
    /// Set when the provider's text mentioned money; cleared only by
    /// turning the keeper off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub halted: bool,
}
impl Ledger {
    /// Records an identity's outcome; [`Outcome::Refused`] also halts the
    /// keeper. A [`SendResult`] with `give_up` needs a separate
    /// [`Ledger::give_up`] call.
    pub fn record(&mut self, identity: &IdentityHash, outcome: Outcome) {
        let entry = self.identities.entry(identity.clone()).or_default();
        entry.last = Some(outcome);
        if outcome == Outcome::Refused {
            self.halted = true;
        }
    }
    /// Stops prompting this identity until the keeper is turned off.
    pub fn give_up(&mut self, identity: &IdentityHash) {
        self.identities.entry(identity.clone()).or_default().gave_up = true;
    }
}

/// Whether the keeper window runs: none when the reading has no such
/// window. A missing, epoch or passed reset means it has not started.
pub fn window_active(usage: &Usage, window: &str, at: u64) -> Option<bool> {
    usage
        .windows
        .iter()
        .find(|w| w.name == window)
        .map(|w| w.resets_at.is_some_and(|reset| reset > at))
}

/// Plans one run over the kind's accounts. Every identity checked (not
/// skipped) has its day and time taken in `ledger` now, whatever happens
/// next: even an identity a halt later in the run stops before it is read
/// or sent waits for the next day. Within one identity, an account with a
/// login goes first, then by label.
pub fn decide(
    settings: &Settings,
    ledger: &mut Ledger,
    candidates: Vec<Candidate>,
    at: u64,
) -> Plan {
    if settings.mode == Mode::Off {
        return Plan::Off;
    }
    if ledger.halted {
        return Plan::Halted;
    }
    let today = utc_day(at);
    let mut items = Vec::new();
    let mut groups: BTreeMap<IdentityHash, Vec<Candidate>> = BTreeMap::new();
    for candidate in candidates {
        match candidate.account.identity.clone() {
            Some(identity) => groups.entry(identity).or_default().push(candidate),
            None => items.push(Item {
                account: candidate.account.id,
                step: Step::Skip(Skip::IdentityUnknown),
            }),
        }
    }
    for (identity, mut group) in groups {
        let needs_login = |c: &Candidate| c.cached.error == Some(ReadError::NeedsLogin);
        group.sort_by(|a, b| {
            (needs_login(a), &a.account.label).cmp(&(needs_login(b), &b.account.label))
        });
        let chosen = group.remove(0);
        items.extend(group.iter().map(|alias| Item {
            account: alias.account.id.clone(),
            step: Step::Skip(Skip::AliasOf {
                account: chosen.account.id.clone(),
            }),
        }));
        let entry = ledger.identities.entry(identity).or_default();
        let skip = if entry.day == Some(today) {
            Some(Skip::CheckedToday)
        } else if entry
            .last_at
            .is_some_and(|last| at < last.saturating_add(MIN_GAP))
        {
            Some(Skip::TooSoon)
        } else {
            None
        };
        if let Some(skip) = skip {
            items.push(Item {
                account: chosen.account.id,
                step: Step::Skip(skip),
            });
            continue;
        }
        entry.day = Some(today);
        entry.last_at = Some(at);
        let cached = &chosen.cached;
        let outcome = if entry.gave_up {
            Some(Outcome::NoWindowAfterSend)
        } else if chosen.sessions > 0 || group.iter().any(|a| a.sessions > 0) {
            Some(Outcome::InUse)
        } else if cached.limit_block(at).is_some() {
            Some(Outcome::Limited)
        } else if chosen.backing_off {
            Some(Outcome::Backoff)
        } else if window_active(&cached.usage, &settings.window, at) == Some(true) {
            // A running window cannot end before its reset: no read needed.
            Some(Outcome::WindowActive)
        } else if needs_login(&chosen) {
            Some(Outcome::NeedsLogin)
        } else {
            None
        };
        if let Some(outcome) = outcome {
            entry.last = Some(outcome);
        }
        items.push(Item {
            account: chosen.account.id,
            step: outcome.map_or(Step::Probe, Step::Done),
        });
    }
    Plan::Check { items }
}

/// What to do after the read before a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterProbe {
    Done(Outcome),
    /// Send the prompt, then [`after_send`].
    Send,
}

/// Judges the fresh read (`None` when it failed).
pub fn after_probe(settings: &Settings, read: Option<&Usage>, at: u64) -> AfterProbe {
    let Some(usage) = read else {
        return AfterProbe::Done(Outcome::ProbeFailed);
    };
    match window_active(usage, &settings.window, at) {
        None => AfterProbe::Done(Outcome::NoWindow),
        Some(true) => AfterProbe::Done(Outcome::WindowActive),
        // Only `on` sends; dry run (or a keeper turned off meanwhile) logs.
        Some(false) if settings.mode != Mode::On => AfterProbe::Done(Outcome::WouldSend),
        Some(false) => AfterProbe::Send,
    }
}

/// How the prompt went.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sent {
    /// False when the prompt could not be started.
    pub started: bool,
    pub timed_out: bool,
    /// The provider answered the prompt without an error.
    pub ok: bool,
    /// The provider's text mentioned money, credits or billing.
    pub money: bool,
}

/// The judged prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SendResult {
    pub outcome: Outcome,
    /// No window after a prompt that went through: give up on the identity.
    pub give_up: bool,
}

/// Judges a prompt from how it went and the read after it (`None` when
/// none was made, `Some(None)` when it failed).
pub fn after_send(
    settings: &Settings,
    sent: Sent,
    after: Option<Option<&Usage>>,
    at: u64,
) -> SendResult {
    let outcome = if !sent.started {
        Outcome::StartFailed
    } else if sent.money {
        Outcome::Refused
    } else if sent.timed_out {
        Outcome::Timeout
    } else if sent.ok {
        Outcome::Sent
    } else {
        Outcome::SendFailed
    };
    if outcome != Outcome::Sent {
        return SendResult {
            outcome,
            give_up: false,
        };
    }
    match after.flatten() {
        // A prompt that went through but, by a good read, started no
        // window won't do better tomorrow.
        Some(usage) => SendResult {
            outcome,
            give_up: window_active(usage, &settings.window, at) != Some(true),
        },
        None => SendResult {
            outcome: Outcome::Unverified,
            give_up: false,
        },
    }
}

#[cfg(test)]
mod tests;
