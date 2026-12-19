//! The fleet gate: one queue for every switch order, fleet-wide.
//!
//! Requests wait in priority classes ([`Class`]: blocked now, then idle,
//! then busy), FIFO within a class. Grants are spaced by the granted kind's
//! switch interval (default 5 s, 0 = unspaced) so runs move one at a time
//! instead of as a herd. Initial launches are not gated. Time is passed in
//! as [`MonoTime`]; nothing here sleeps or reads a clock.
//!
//! **Lanes (pending Wolf's confirmation).** Spacing is kept per *lane*, and
//! [`lane`] puts each kind in its own: a grant of kind K waits K's interval
//! since the last grant of K, and a waiting head of one kind never holds up
//! another kind. The alternative reading of the spec (one fleet-wide
//! spacing, the next grant of any kind waiting the granted kind's interval
//! since the last grant of any kind) is [`lane`] returning one lane for
//! every kind. See docs/ASWAPD-DESIGN.md, section 8 (Fleet gate).
use crate::{account::KindId, time::MonoTime};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};

/// The default switch interval per kind.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(5);
/// How long a `Now` order may take before it counts as failed.
pub const NOW_DEADLINE: Duration = Duration::from_secs(60);
/// How long an `AtIdle` order may take before it counts as failed.
pub const AT_IDLE_DEADLINE: Duration = Duration::from_secs(600);

/// A request's priority class, highest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Class {
    /// The run is blocked now (in the order its evidence arrived).
    BlockedNow,
    /// The run is idle.
    Idle,
    /// The run is busy: it switches at its next idle point.
    Busy,
}

/// When the supervisor executes a granted order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum When {
    Now,
    /// At the run's next idle point.
    AtIdle,
}
impl When {
    /// A blocked or idle run switches now; a busy run, or any proactive
    /// move (a threshold crossing), at its next idle point.
    pub fn of(class: Class, proactive: bool) -> Self {
        if proactive || class == Class::Busy {
            Self::AtIdle
        } else {
            Self::Now
        }
    }
    /// The order's deadline when granted at `granted`.
    pub fn deadline(self, granted: MonoTime) -> MonoTime {
        granted.after(match self {
            Self::Now => NOW_DEADLINE,
            Self::AtIdle => AT_IDLE_DEADLINE,
        })
    }
}

/// The switch interval of every kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spacing {
    /// For a kind not listed.
    pub default: Duration,
    pub per_kind: BTreeMap<KindId, Duration>,
}
impl Default for Spacing {
    fn default() -> Self {
        Self {
            default: DEFAULT_INTERVAL,
            per_kind: BTreeMap::new(),
        }
    }
}
impl Spacing {
    pub fn interval(&self, kind: &KindId) -> Duration {
        self.per_kind.get(kind).copied().unwrap_or(self.default)
    }
}

/// The spacing lane of a kind. The whole lane policy is this function: see
/// the module docs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Lane(Option<KindId>);
pub fn lane(kind: &KindId) -> Lane {
    Lane(Some(kind.clone()))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Waiting<R> {
    run: R,
    kind: KindId,
    class: Class,
    when: When,
    /// Arrival order within the gate.
    seq: u64,
}

/// A granted order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant<R> {
    pub run: R,
    pub kind: KindId,
    pub when: When,
    pub at: MonoTime,
    pub deadline: MonoTime,
}

/// A waiting run's place in line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place<R> {
    pub run: R,
    /// 1-based, in its lane.
    pub position: usize,
    /// When it would be granted if nothing else arrives ahead of it.
    pub eta: MonoTime,
}

/// The gate's state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gate<R> {
    queue: Vec<Waiting<R>>,
    last: BTreeMap<Lane, MonoTime>,
    next_seq: u64,
}
impl<R> Default for Gate<R> {
    fn default() -> Self {
        Self {
            queue: Vec::new(),
            last: BTreeMap::new(),
            next_seq: 0,
        }
    }
}
impl<R: Clone + PartialEq> Gate<R> {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Queues `run`. A run already waiting keeps its place, unless it moves
    /// to a higher class (it became blocked): then it joins that class at
    /// its tail, as its evidence just arrived. `when` is updated either way.
    pub fn request(&mut self, run: R, kind: KindId, class: Class, when: When) {
        if let Some(w) = self.queue.iter_mut().find(|w| w.run == run) {
            w.when = when;
            w.kind = kind;
            if class < w.class {
                w.class = class;
                w.seq = self.next_seq;
                self.next_seq += 1;
            }
        } else {
            self.queue.push(Waiting {
                run,
                kind,
                class,
                when,
                seq: self.next_seq,
            });
            self.next_seq += 1;
        }
        self.queue.sort_by_key(|w| (w.class, w.seq));
    }

    /// Drops `run` from the queue (it exited, or its order is moot).
    pub fn withdraw(&mut self, run: &R) -> bool {
        let before = self.queue.len();
        self.queue.retain(|w| &w.run != run);
        self.queue.len() != before
    }

    fn ready(&self, lane: &Lane, interval: Duration, now: MonoTime) -> MonoTime {
        match self.last.get(lane) {
            Some(last) if !interval.is_zero() => last.after(interval).max(now),
            _ => now,
        }
    }

    /// Grants every order due at `now`: per lane, its head once the
    /// interval since the lane's last grant has passed (every waiting run
    /// of an unspaced kind).
    pub fn poll(&mut self, now: MonoTime, spacing: &Spacing) -> Vec<Grant<R>> {
        let mut grants = Vec::new();
        let mut held: Vec<Lane> = Vec::new();
        let mut i = 0;
        while i < self.queue.len() {
            let w = &self.queue[i];
            let l = lane(&w.kind);
            let interval = spacing.interval(&w.kind);
            if held.contains(&l) || self.ready(&l, interval, now) > now {
                if !held.contains(&l) {
                    held.push(l);
                }
                i += 1;
                continue;
            }
            let w = self.queue.remove(i);
            if !interval.is_zero() {
                held.push(l.clone());
            }
            self.last.insert(l, now);
            grants.push(Grant {
                deadline: w.when.deadline(now),
                run: w.run,
                kind: w.kind,
                when: w.when,
                at: now,
            });
        }
        grants
    }

    /// Every waiting run's place in line at `now`, in queue order.
    pub fn places(&self, now: MonoTime, spacing: &Spacing) -> Vec<Place<R>> {
        let mut lanes: BTreeMap<Lane, (usize, MonoTime)> = BTreeMap::new();
        self.queue
            .iter()
            .map(|w| {
                let l = lane(&w.kind);
                let interval = spacing.interval(&w.kind);
                let ready = self.ready(&l, interval, now);
                let (count, eta) = lanes
                    .entry(l)
                    .and_modify(|(n, eta)| {
                        *n += 1;
                        *eta = eta.after(interval);
                    })
                    .or_insert((1, ready));
                Place {
                    run: w.run.clone(),
                    position: *count,
                    eta: *eta,
                }
            })
            .collect()
    }

    /// When the next grant falls due; none when nothing waits.
    pub fn next_due(&self, now: MonoTime, spacing: &Spacing) -> Option<MonoTime> {
        self.queue
            .iter()
            .map(|w| self.ready(&lane(&w.kind), spacing.interval(&w.kind), now))
            .min()
    }
}

#[cfg(test)]
mod tests;
