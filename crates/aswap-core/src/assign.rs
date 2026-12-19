//! Fleet-wide assignment: which account each affected run moves to.
//!
//! [`assign`] takes the runs to place (a fan-out after a limit, a threshold
//! crossing, or new launches) and every account with its reading and live
//! load, and assigns greedily, most-constrained run first (fewest eligible
//! accounts; ties in the caller's order, which is evidence order). Each
//! account is judged by its use plus a **load debit** of `spread_debit`
//! points per run on it or on an alias of it (one identity shares quota),
//! counting runs already there and runs assigned in this call, so runs
//! spread instead of herding onto the single best account. The rule itself
//! is the single-run [`Select::pick_scored`] over these debited numbers:
//! the threshold, `prefer`, hysteresis and cooldown judge debited use (for
//! a proactive move, the current account's raw use must exceed the
//! target's debited use by the hysteresis); the last resort admits any
//! account whose *raw* use is under 100 % and takes the least debited, so
//! the debit spreads runs but never refuses an account with quota left. A
//! forced run with nowhere to go waits.
//!
//! A launch pinned to `--account X` starts on X unless X is excluded; then
//! a plain pin waits and `--account X --auto` is placed like any launch.
//!
//! The returned [`Plan`] is also the selection trace: every run's eligible
//! accounts with their debited scores, every exclusion with its fixed
//! reason, and the outcome. It carries account ids and numbers only, never
//! labels, so it is safe to log.
//! See docs/ASWAPD-DESIGN.md, section 8 (Fan-out step 2, D18).
use crate::{
    account::{Account, AccountId, IdentityHash, KindId},
    host::HostPolicy,
    select::{COOLDOWN_SECONDS, Candidate, DEFAULT_THRESHOLD, Force, Prefer, Select, candidate},
    usage::{Cached, Health},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Points of debit per run on an account (D18).
pub const DEFAULT_SPREAD_DEBIT: f64 = 10.0;

/// One kind's auto-switch settings, as assignment needs them.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// Switch away at or over this percentage.
    pub threshold: f64,
    pub prefer: Prefer,
    /// Points of debit per run on an account.
    pub spread_debit: f64,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_THRESHOLD,
            prefer: Prefer::default(),
            spread_debit: DEFAULT_SPREAD_DEBIT,
        }
    }
}

/// Why settings were refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsError {
    /// The threshold is not a number from 0 to 100.
    Threshold,
    /// The spread debit is not a finite number from 0 to 100.
    SpreadDebit,
}
impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Threshold => "threshold outside 0 to 100",
            Self::SpreadDebit => "spread debit outside 0 to 100",
        })
    }
}
impl std::error::Error for SettingsError {}

impl Settings {
    /// Checks the ranges, for whoever parses settings.
    pub fn check(&self) -> Result<(), SettingsError> {
        if !(0.0..=100.0).contains(&self.threshold) {
            return Err(SettingsError::Threshold);
        }
        if !(0.0..=100.0).contains(&self.spread_debit) {
            return Err(SettingsError::SpreadDebit);
        }
        Ok(())
    }
    /// The settings [`assign`] uses: each value clamped into its range,
    /// a value that is not a number replaced by its default.
    pub fn clamped(self) -> Self {
        let clamp = |v: f64, default: f64| {
            if v.is_nan() {
                default
            } else {
                v.clamp(0.0, 100.0)
            }
        };
        Self {
            threshold: clamp(self.threshold, DEFAULT_THRESHOLD),
            prefer: self.prefer,
            spread_debit: clamp(self.spread_debit, DEFAULT_SPREAD_DEBIT),
        }
    }
}

/// One account as assignment sees it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pool {
    pub account: Account,
    /// Its usable reading as numbers.
    pub reading: Candidate,
    /// Its reading as a run of one model family sees it (when the kind
    /// reports quota per family); a run of a family not listed here uses
    /// [`Pool::reading`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub families: BTreeMap<String, Candidate>,
    /// The models it is known to serve; none when unknown (unknown is
    /// eligible, D4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<BTreeSet<String>>,
    /// Held by a confirmed limit block (its own or an alias's).
    pub blocked: bool,
    pub needs_login: bool,
    /// Live runs on it now, fleet-wide.
    pub load: u32,
}
impl Pool {
    /// The account with its cached reading at `at`; `needs_login` comes
    /// from the reading.
    pub fn from_cached(
        account: Account,
        cached: &Cached,
        at: u64,
        blocked: bool,
        load: u32,
    ) -> Self {
        Self {
            account,
            reading: candidate(cached, at),
            families: BTreeMap::new(),
            models: None,
            blocked,
            needs_login: cached.health(at) == Health::NeedsLogin,
            load,
        }
    }
    fn view(&self, family: Option<&str>) -> Candidate {
        family
            .and_then(|f| self.families.get(f))
            .copied()
            .unwrap_or(self.reading)
    }
    /// Aliases (one identity) share one load.
    fn load_key(&self) -> LoadKey {
        match &self.account.identity {
            Some(identity) => LoadKey::Identity(identity.clone()),
            None => LoadKey::Account(self.account.id.clone()),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum LoadKey {
    Identity(IdentityHash),
    Account(AccountId),
}

/// How a run chose its account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Any allowed account.
    Auto,
    /// `--account X` without `--auto`: launched on X, then told, never
    /// moved. A pinned launch (either mode) takes X whenever X is not
    /// excluded, whatever its reading, like today's `--account X`.
    Pinned(AccountId),
    /// `--account X --auto`: starts on X (reserved or not) and moves.
    PinnedAuto(AccountId),
}
impl Mode {
    /// The account the run is pinned to, if any.
    pub fn pin(&self) -> Option<&AccountId> {
        match self {
            Self::Auto => None,
            Self::Pinned(id) | Self::PinnedAuto(id) => Some(id),
        }
    }
}

/// One run to place.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run<R> {
    pub id: R,
    pub kind: KindId,
    /// Its account now; none for a new launch.
    pub account: Option<AccountId>,
    pub mode: Mode,
    /// What pushes it: [`Force::Exhausted`] after a confirmed limit (moves
    /// or waits), [`Force::Stale`], or [`Force::None`] for a threshold
    /// crossing (hysteresis and cooldown apply). A new launch is always
    /// placed as forced.
    pub force: Force,
    /// When it last switched (Unix seconds; 0 never).
    pub last_switch: u64,
    /// Run-scoped exclusions (refusals, model rejections). Each covers
    /// the account's aliases too (same identity).
    #[serde(default)]
    pub rejected: BTreeSet<AccountId>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub family: Option<String>,
    /// Its host's policy.
    #[serde(default)]
    pub policy: HostPolicy,
}

/// Why an account of the run's kind is not a target for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Exclusion {
    /// The run is on it.
    Current,
    Blocked,
    NeedsLogin,
    /// Reserved, and not this run's `--account`.
    Reserved,
    /// In the run's rejected set.
    Rejected,
    /// Known not to serve the run's model.
    Model,
    /// The run's host policy refuses it.
    Policy,
}

/// The identities of the accounts `run` rejected, as `pool` knows them:
/// rejecting an account rejects its aliases.
pub fn rejected_identities<R>(run: &Run<R>, pool: &[Pool]) -> BTreeSet<IdentityHash> {
    pool.iter()
        .filter(|p| run.rejected.contains(&p.account.id))
        .filter_map(|p| p.account.identity.clone())
        .collect()
}

/// The fixed reason `account` is no target for `run`, if any;
/// `rejected` is [`rejected_identities`] of the run.
pub fn exclusion<R>(
    run: &Run<R>,
    rejected: &BTreeSet<IdentityHash>,
    pool: &Pool,
) -> Option<Exclusion> {
    let account = &pool.account;
    Some(if run.account.as_ref() == Some(&account.id) {
        Exclusion::Current
    } else if pool.blocked {
        Exclusion::Blocked
    } else if pool.needs_login {
        Exclusion::NeedsLogin
    } else if !account.allowed(run.mode.pin()) {
        Exclusion::Reserved
    } else if run.rejected.contains(&account.id)
        || account
            .identity
            .as_ref()
            .is_some_and(|i| rejected.contains(i))
    {
        Exclusion::Rejected
    } else if let (Some(model), Some(models)) = (&run.model, &pool.models)
        && !models.contains(model)
    {
        Exclusion::Model
    } else if !run.policy.allows(account) {
        Exclusion::Policy
    } else {
        return None;
    })
}

/// Accounts of a run's kind that are no target for it, and why.
type Excluded = Vec<(AccountId, Exclusion)>;

/// What happens to one run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// Switch to `to`; `last_resort` when no account stayed under the
    /// threshold after the debit.
    Move { to: AccountId, last_resort: bool },
    /// Nothing better (not forced): it keeps its account.
    Stay,
    /// Forced, and no account can take it: it stays blocked until one
    /// frees up.
    Wait,
    /// Pinned without `--auto`: told, not moved.
    Told,
}

/// One eligible account's numbers when the run was placed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scored {
    pub account: AccountId,
    /// Its use, as the run's family sees it.
    pub used: Option<f64>,
    /// Its use plus the debit for its load at that moment.
    pub debited: Option<f64>,
    pub weekly_reset: Option<u64>,
    pub load: u32,
}

/// One run's placement, in the order runs were placed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Step<R> {
    pub run: R,
    pub outcome: Outcome,
    pub eligible: Vec<Scored>,
    pub excluded: Vec<(AccountId, Exclusion)>,
}

/// The whole assignment, and its trace.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Plan<R> {
    pub at: u64,
    pub steps: Vec<Step<R>>,
}
impl<R: PartialEq> Plan<R> {
    pub fn outcome(&self, run: &R) -> Option<&Outcome> {
        self.steps
            .iter()
            .find(|s| &s.run == run)
            .map(|s| &s.outcome)
    }
}

/// Places `runs` on the accounts of `pool` at `at`, with each kind's
/// settings from `settings` (the default for a kind not listed).
pub fn assign<R: Clone>(
    runs: &[Run<R>],
    pool: &[Pool],
    settings: &BTreeMap<KindId, Settings>,
    at: u64,
) -> Plan<R> {
    let mut load: BTreeMap<LoadKey, u32> = BTreeMap::new();
    for p in pool {
        *load.entry(p.load_key()).or_default() += p.load;
    }
    let candidates = |run: &Run<R>| -> (Vec<usize>, Excluded) {
        let mut eligible = Vec::new();
        let mut excluded = Vec::new();
        let rejected = rejected_identities(run, pool);
        for (i, p) in pool.iter().enumerate() {
            if p.account.kind != run.kind {
                continue;
            }
            match exclusion(run, &rejected, p) {
                Some(why) => excluded.push((p.account.id.clone(), why)),
                None => eligible.push(i),
            }
        }
        (eligible, excluded)
    };
    let mut order: Vec<(usize, Vec<usize>, Excluded, Option<usize>)> = runs
        .iter()
        .enumerate()
        .map(|(i, run)| {
            let (eligible, excluded) = candidates(run);
            // A launch pinned to an eligible account: its one destination.
            let pin = run
                .mode
                .pin()
                .filter(|_| run.account.is_none())
                .and_then(|pin| eligible.iter().position(|&k| &pool[k].account.id == pin));
            (i, eligible, excluded, pin)
        })
        .collect();
    // Most constrained first: a run that is never moved (pinned without
    // `--auto`, unless launching on its pin) has no choice, a pinned launch
    // exactly one (ahead of other one-choice runs, so they see its load),
    // any other run as many as are eligible. The sort is stable, so ties
    // keep input order.
    order.sort_by_key(|(i, eligible, _, pin)| {
        let run = &runs[*i];
        match (pin, &run.mode) {
            (Some(_), _) => (1, false),
            (None, Mode::Pinned(_)) => (0, false),
            (None, _) => (eligible.len(), true),
        }
    });

    let mut steps = Vec::with_capacity(runs.len());
    for (i, eligible, excluded, pin) in order {
        let run = &runs[i];
        let s = settings
            .get(&run.kind)
            .copied()
            .unwrap_or_default()
            .clamped();
        let family = run.family.as_deref();
        let scored: Vec<Scored> = eligible
            .iter()
            .map(|&k| {
                let p = &pool[k];
                let view = p.view(family);
                let n = load.get(&p.load_key()).copied().unwrap_or(0);
                Scored {
                    account: p.account.id.clone(),
                    used: view.used,
                    debited: view.used.map(|u| u + s.spread_debit * f64::from(n)),
                    weekly_reset: view.weekly_reset,
                    load: n,
                }
            })
            .collect();
        if let Some(k) = pin {
            let target = &pool[eligible[k]];
            *load.entry(target.load_key()).or_default() += 1;
            steps.push(Step {
                run: run.id.clone(),
                outcome: Outcome::Move {
                    to: target.account.id.clone(),
                    last_resort: false,
                },
                eligible: scored,
                excluded,
            });
            continue;
        }
        if matches!(run.mode, Mode::Pinned(_)) {
            // Told when running; a launch whose pin is excluded waits.
            let outcome = if run.account.is_some() {
                Outcome::Told
            } else {
                Outcome::Wait
            };
            steps.push(Step {
                run: run.id.clone(),
                outcome,
                eligible: scored,
                excluded,
            });
            continue;
        }
        let raw: Vec<Candidate> = scored
            .iter()
            .map(|c| Candidate {
                used: c.used,
                weekly_reset: c.weekly_reset,
            })
            .collect();
        let debited: Vec<Candidate> = scored
            .iter()
            .map(|c| Candidate {
                used: c.debited,
                weekly_reset: c.weekly_reset,
            })
            .collect();
        let current = run
            .account
            .as_ref()
            .and_then(|id| pool.iter().find(|p| &p.account.id == id));
        let force = if run.account.is_none() {
            Force::Exhausted
        } else {
            run.force
        };
        let select = Select {
            current: current.and_then(|p| p.view(family).used),
            threshold: s.threshold,
            prefer: s.prefer,
            cooling: at.saturating_sub(run.last_switch) < COOLDOWN_SECONDS,
            pinned: run.account.is_some() && run.account.as_ref() == run.mode.pin(),
            force,
        };
        let outcome = match select.pick_scored(&raw, &debited) {
            Some(k) => {
                let target = &pool[eligible[k]];
                *load.entry(target.load_key()).or_default() += 1;
                if let Some(from) = current
                    && let Some(n) = load.get_mut(&from.load_key())
                {
                    *n = n.saturating_sub(1);
                }
                Outcome::Move {
                    to: target.account.id.clone(),
                    last_resort: debited[k].used.is_some_and(|v| v >= s.threshold),
                }
            }
            None if force == Force::Exhausted => Outcome::Wait,
            None => Outcome::Stay,
        };
        steps.push(Step {
            run: run.id.clone(),
            outcome,
            eligible: scored,
            excluded,
        });
    }
    Plan { at, steps }
}

#[cfg(test)]
mod tests;
