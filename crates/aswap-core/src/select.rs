//! Single-run account selection.
//!
//! [`choose`] and [`prefer_at_launch`] judge one run's accounts from their
//! readings. They reduce the accounts to numbers ([`Candidate`]) and leave
//! the rule itself to [`Select::pick`] and [`earlier_reset`], which see no
//! account, reading or label. The fleet-wide [`crate::assign`] (load
//! spreading across runs) feeds the same rule debited candidates.
use crate::{
    account::{Account, AccountId},
    usage::{Cached, Health},
};
use serde::{Deserialize, Serialize};

/// A switch for headroom alone must land at least this many points lower.
pub const HYSTERESIS_POINTS: f64 = 10.0;
/// No switch for headroom alone within this many seconds of the last one.
pub const COOLDOWN_SECONDS: u64 = 300;
/// The last resort takes any account under this.
pub const LAST_RESORT_CEILING: f64 = 100.0;
/// The default switch threshold, in percent used.
pub const DEFAULT_THRESHOLD: f64 = 90.0;

/// How eligible accounts are ranked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Prefer {
    /// The lowest used percentage.
    Headroom,
    /// The soonest weekly reset (quota that would expire unused goes
    /// first), then the lowest used percentage.
    #[default]
    WeeklyReset,
}

/// A kind's auto-switch settings, as selection needs them.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    /// Switch away at or over this percentage.
    pub threshold: f64,
    pub prefer: Prefer,
    /// When this run last switched (Unix seconds; 0 never).
    pub last_switch: u64,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_THRESHOLD,
            prefer: Prefer::default(),
            last_switch: 0,
        }
    }
}

/// One other account, as numbers only.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    /// Its usable reading's highest use; none when not usable.
    pub used: Option<f64>,
    /// When its account-wide weekly window resets.
    pub weekly_reset: Option<u64>,
}

/// What pushes the run off its current account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Force {
    /// Nothing: only crossing the threshold moves it, with hysteresis and
    /// cooldown.
    None,
    /// Its reading went stale: move to any account under the threshold.
    Stale,
    /// It is out (a limit, exhausted, its login gone, or no longer allowed):
    /// move under the threshold, else to the last resort.
    Exhausted,
}

/// The single-run rule over numbers.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Select {
    /// The current account's usable use.
    pub current: Option<f64>,
    pub threshold: f64,
    pub prefer: Prefer,
    /// Within the cooldown of the last switch.
    pub cooling: bool,
    /// The run is pinned to its current account.
    pub pinned: bool,
    pub force: Force,
}
impl Select {
    /// The index of the candidate to switch to; none to stay.
    pub fn pick(&self, candidates: &[Candidate]) -> Option<usize> {
        self.pick_scored(candidates, candidates)
    }

    /// [`Select::pick`] when the ranking score differs from the reading:
    /// `scored[i]` is `raw[i]` with its use raised (the fleet's load
    /// debit). The threshold pass, `prefer` and hysteresis judge the
    /// scores; the last resort admits any candidate whose *raw* use is
    /// under [`LAST_RESORT_CEILING`] and takes the lowest score, so a load
    /// debit ranks accounts but never refuses one with quota left.
    pub fn pick_scored(&self, raw: &[Candidate], scored: &[Candidate]) -> Option<usize> {
        debug_assert_eq!(raw.len(), scored.len());
        if self.force == Force::None
            && (self.pinned || self.cooling || self.current.is_none_or(|v| v < self.threshold))
        {
            return None;
        }
        let forced = self.force != Force::None;
        let under_threshold = rank(scored, self.prefer, |_, c| {
            c.used.filter(|v| {
                *v < self.threshold
                    && (forced || self.current.is_some_and(|u| u - v >= HYSTERESIS_POINTS))
            })
        });
        under_threshold.or_else(|| {
            (self.force == Force::Exhausted)
                .then(|| {
                    rank(scored, Prefer::Headroom, |i, c| {
                        c.used
                            .filter(|_| raw[i].used.is_some_and(|v| v < LAST_RESORT_CEILING))
                    })
                })
                .flatten()
        })
    }
}

/// The launch-time move: under [`Prefer::WeeklyReset`], the best candidate
/// under `threshold` when its weekly reset is strictly sooner than
/// `current_reset` (or the current one has none). Candidates include the
/// current account; the caller ignores a pick of it.
pub fn earlier_reset(
    candidates: &[Candidate],
    threshold: f64,
    current_reset: Option<u64>,
) -> Option<usize> {
    let best = rank(candidates, Prefer::WeeklyReset, |_, c| {
        c.used.filter(|v| *v < threshold)
    })?;
    let sooner = match (candidates[best].weekly_reset, current_reset) {
        (Some(x), Some(y)) => x < y,
        (Some(_), None) => true,
        _ => false,
    };
    sooner.then_some(best)
}

/// The best candidate by `prefer` among those `used` admits (soonest
/// weekly reset first under [`Prefer::WeeklyReset`], unknown resets last;
/// then the lowest use; ties to the earliest index).
fn rank(
    candidates: &[Candidate],
    prefer: Prefer,
    used: impl Fn(usize, &Candidate) -> Option<f64>,
) -> Option<usize> {
    candidates
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let reset = match prefer {
                Prefer::Headroom => None,
                Prefer::WeeklyReset => c.weekly_reset,
            };
            Some((
                i,
                (prefer == Prefer::WeeklyReset && reset.is_none(), reset),
                used(i, c)?,
            ))
        })
        .min_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.2.total_cmp(&b.2))
                .then_with(|| a.0.cmp(&b.0))
        })
        .map(|(i, _, _)| i)
}
/// An account's reading as numbers.
pub(crate) fn candidate(cached: &Cached, at: u64) -> Candidate {
    Candidate {
        used: cached.used(at),
        weekly_reset: cached.usage.weekly_reset(at),
    }
}

/// The account a run on `current` should switch to now, if any.
///
/// `limited` says the run itself hit a limit. A run moves when its account
/// is out (limited, exhausted, its login gone, or reserved for another
/// pin), when its reading went stale (unless pinned to it), or when it is
/// at or over the threshold, not pinned and not within the cooldown; then
/// only to an account at least [`HYSTERESIS_POINTS`] lower. Targets are
/// allowed accounts with a usable reading under the threshold, ranked by
/// the policy; an account that is out may also take the last resort: the
/// least-used account under 100 %.
pub fn choose<'a>(
    current: &AccountId,
    entries: &'a [(Account, Cached)],
    policy: &Policy,
    at: u64,
    limited: bool,
    pinned: Option<&AccountId>,
) -> Option<&'a Account> {
    let (account, cached) = entries.iter().find(|(a, _)| &a.id == current)?;
    let health = cached.health(at);
    let force = if limited || !account.allowed(pinned) || cached.unusable(at) {
        Force::Exhausted
    } else if health == Health::Stale && pinned != Some(current) && cached.fetched_at > 0 {
        Force::Stale
    } else {
        Force::None
    };
    let others: Vec<&(Account, Cached)> = entries
        .iter()
        .filter(|(a, _)| &a.id != current && a.allowed(pinned))
        .collect();
    let candidates: Vec<Candidate> = others.iter().map(|(_, c)| candidate(c, at)).collect();
    let select = Select {
        current: cached.used(at),
        threshold: policy.threshold,
        prefer: policy.prefer,
        cooling: at.saturating_sub(policy.last_switch) < COOLDOWN_SECONDS,
        pinned: pinned == Some(current),
        force,
    };
    select.pick(&candidates).map(|i| &others[i].0)
}

/// A move that quota does not force: under [`Prefer::WeeklyReset`], a new
/// launch moves to an allowed account under the threshold whose weekly
/// window resets strictly sooner than the current one's. Running sessions
/// are never moved for this; only [`choose`] moves them.
pub fn prefer_at_launch<'a>(
    current: &AccountId,
    entries: &'a [(Account, Cached)],
    policy: &Policy,
    at: u64,
) -> Option<&'a Account> {
    if policy.prefer != Prefer::WeeklyReset {
        return None;
    }
    let (_, mine) = entries.iter().find(|(a, _)| &a.id == current)?;
    let allowed: Vec<&(Account, Cached)> =
        entries.iter().filter(|(a, _)| a.allowed(None)).collect();
    let candidates: Vec<Candidate> = allowed.iter().map(|(_, c)| candidate(c, at)).collect();
    let best = earlier_reset(&candidates, policy.threshold, mine.usage.weekly_reset(at))?;
    let account = &allowed[best].0;
    (&account.id != current).then_some(account)
}

#[cfg(test)]
mod tests;
