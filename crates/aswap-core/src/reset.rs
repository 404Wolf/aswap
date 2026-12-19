//! When to redeem a usage-limit reset credit, and on which account.
//!
//! Some kinds let an account hold earned, expiring credits that reset its
//! windows. They are a limited allowance, so one is spent only when every
//! usable account of the kind is out of usage, and then on the account
//! whose quota would come back by itself the latest. [`decide`] is that
//! rule; the action that drives the TUI, its journal and its retries live
//! in aswapd.
use crate::{
    account::{Account, AccountId, KindId},
    time::duration_text,
    usage::{Cached, ReadError, ResetCredit},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// No new decision for this long after a redemption that may have spent a credit.
pub const COOLDOWN: u64 = 3600;

/// Whether redemption is on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    Off,
    /// Decide and log, never redeem.
    DryRun,
    On,
}

/// The kind's reset settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub mode: Mode,
    /// Also count a used-up window shorter than a week (the 5-hour one);
    /// by default only a used-up weekly window makes an account out.
    pub session_windows: bool,
}

/// What the action's journal says, as the rule needs it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    /// Set when an offer or a response mentioned money, or resets in a row
    /// never restored quota; cleared only by turning resets off.
    pub halted: bool,
    /// When the last redemption that may have spent a credit was attempted.
    pub last_spend: Option<u64>,
    /// The account of the last redemption, while its post-reset reads
    /// have not shown it usable.
    pub verifying: Option<AccountId>,
    /// Accounts not to reset before the given time.
    pub skipped: BTreeMap<AccountId, u64>,
    /// A redemption whose outcome is unknown, paused until resolved.
    pub unresolved: Option<AccountId>,
}
impl History {
    fn cooldown_until(&self) -> Option<u64> {
        self.last_spend.map(|at| at.saturating_add(COOLDOWN))
    }
    fn skipped(&self, account: &AccountId, at: u64) -> bool {
        self.skipped.get(account).is_some_and(|until| *until > at)
    }
}

/// What to redeem, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub account: AccountId,
    #[serde(skip)]
    pub credit_id: String,
    /// When the account's quota would come back by itself.
    pub resets_at: u64,
    pub credit_expires_at: Option<u64>,
    pub reason: String,
}

/// Why nothing is redeemed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
pub enum Hold {
    Off,
    Halted,
    NoAccounts,
    Cooldown {
        until: u64,
    },
    /// The last redemption's account has not read usable yet.
    Verifying {
        account: AccountId,
    },
    /// A paused redemption is unresolved.
    Unresolved {
        account: AccountId,
    },
    /// This account's usage, or the reset of a used-up window, is unknown.
    UsageUnknown {
        account: AccountId,
    },
    /// This account still has usage left.
    Headroom {
        account: AccountId,
    },
    /// No eligible account holds an available credit.
    NoCredit,
    /// Whether this account has a usable credit is not known, and it could
    /// outrank the best known candidate.
    AvailabilityUnknown {
        account: AccountId,
    },
    /// An available credit's text mentions money.
    Money {
        account: AccountId,
    },
}

// Verbatim from the current binary's reset guard: never shorten this list.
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

/// The pool is out when every usable account of the kind (not reserved,
/// login not gone) is out of usage: a used-up weekly window that has not
/// reset (or, with `session_windows`, any used-up window). Unknown usage on
/// a usable account defers. Returns each usable account's index with its
/// recovery boundary: the latest reset among its used-up windows.
fn guard(
    kind: &KindId,
    entries: &[(Account, Cached)],
    settings: &Settings,
    at: u64,
) -> Result<Vec<(usize, u64)>, Hold> {
    let mut usable = Vec::new();
    for (index, (account, cache)) in entries.iter().enumerate() {
        if &account.kind != kind
            || !account.allowed(None)
            || cache.error == Some(ReadError::NeedsLogin)
        {
            continue;
        }
        let unknown = || Hold::UsageUnknown {
            account: account.id.clone(),
        };
        cache.used(at).ok_or_else(unknown)?;
        let boundary = cache
            .usage
            .windows
            .iter()
            .filter(|w| w.resets_at.is_some_and(|r| r > at))
            .filter(|w| settings.session_windows || w.is_weekly() || w.name == "weekly")
            .filter(|w| w.used_percent >= 100.0)
            .filter_map(|w| w.resets_at)
            .max()
            .ok_or_else(|| Hold::Headroom {
                account: account.id.clone(),
            })?;
        usable.push((index, boundary));
    }
    if usable.is_empty() {
        return Err(Hold::NoAccounts);
    }
    Ok(usable)
}

/// What a reading says about its reset credits.
enum Credit<'a> {
    Known(&'a ResetCredit),
    None,
    /// No count, no listed details, or a count the listed credits don't explain.
    Unknown,
}
fn credit_of(cache: &Cached, at: u64) -> Result<Credit<'_>, ()> {
    let Some(count) = cache.usage.available_resets else {
        return Ok(Credit::Unknown);
    };
    if count == 0 {
        return Ok(Credit::None);
    }
    let Some(listed) = &cache.usage.reset_credits else {
        return Ok(Credit::Unknown);
    };
    let credits: Vec<&ResetCredit> = listed.iter().filter(|c| c.usable(at)).collect();
    if credits.iter().any(|c| credit_mentions_money(c)) {
        return Err(());
    }
    let soonest = |c: &&ResetCredit| (c.expires_at.unwrap_or(u64::MAX), c.id.clone());
    Ok(credits
        .into_iter()
        .min_by(|a, b| soonest(a).cmp(&soonest(b)))
        .map_or(Credit::Unknown, Credit::Known))
}

/// The rule, without I/O: redeem nothing unless every usable account of
/// `kind` is out of usage; then pick the unreserved account with an
/// available, money-free credit whose quota comes back farthest away. Ties
/// go to the credit expiring soonest, then to the account label. Unknown
/// usage or reset times mean no reset; one account's money-mentioning offer
/// refuses the whole decision; an account whose credits are unknown and
/// that could be the right one defers it (never consume to find out).
pub fn decide(
    kind: &KindId,
    settings: &Settings,
    entries: &[(Account, Cached)],
    history: &History,
    at: u64,
) -> Result<Decision, Hold> {
    if settings.mode == Mode::Off {
        return Err(Hold::Off);
    }
    if history.halted {
        return Err(Hold::Halted);
    }
    if let Some(until) = history.cooldown_until().filter(|until| *until > at) {
        return Err(Hold::Cooldown { until });
    }
    if let Some(account) = &history.verifying {
        return Err(Hold::Verifying {
            account: account.clone(),
        });
    }
    if let Some(account) = &history.unresolved {
        return Err(Hold::Unresolved {
            account: account.clone(),
        });
    }
    let usable = guard(kind, entries, settings, at)?;
    let accounts = usable.len();
    let mut best: Option<(u64, u64, &Account, &ResetCredit)> = None;
    let mut unknown: Option<(u64, &Account)> = None;
    for (index, boundary) in usable {
        let (account, cache) = &entries[index];
        if history.skipped(&account.id, at) {
            continue;
        }
        let credit = match credit_of(cache, at) {
            Ok(Credit::Known(credit)) => credit,
            Ok(Credit::None) => continue,
            Ok(Credit::Unknown) => {
                if unknown.is_none_or(|(b, _)| boundary > b) {
                    unknown = Some((boundary, account));
                }
                continue;
            }
            Err(()) => {
                return Err(Hold::Money {
                    account: account.id.clone(),
                });
            }
        };
        let expires = credit.expires_at.unwrap_or(u64::MAX);
        let key = |b: u64, e: u64, a: &Account| (std::cmp::Reverse(b), e, a.label.clone());
        if best.is_none_or(|(b, e, a, _)| key(boundary, expires, account) < key(b, e, a)) {
            best = Some((boundary, expires, account, credit));
        }
    }
    if let Some((boundary, account)) = unknown
        && best.is_none_or(|(b, _, _, _)| boundary >= b)
    {
        return Err(Hold::AvailabilityUnknown {
            account: account.id.clone(),
        });
    }
    let (resets_at, _, account, credit) = best.ok_or(Hold::NoCredit)?;
    Ok(Decision {
        account: account.id.clone(),
        credit_id: credit.id.clone(),
        resets_at,
        credit_expires_at: credit.expires_at,
        reason: format!(
            "all {accounts} usable {kind} accounts are out of usage; {}'s quota comes back farthest away, in {}",
            account.label,
            duration_text(resets_at.saturating_sub(at))
        ),
    })
}

#[cfg(test)]
mod tests;
