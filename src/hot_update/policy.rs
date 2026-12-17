//! V1 contains only numbers, flags and enums. In particular, never pass
//! accounts, Cached, session arguments, paths, auth or terminal contents here.
use crate::store::Prefer;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(crate) struct Candidate {
    pub used: Option<f64>,
    pub last_known: Option<f64>,
    pub weekly: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Decision {
    Select {
        candidates: Vec<Candidate>,
        threshold: f64,
        prefer: Prefer,
        exhausted: bool,
        current: Option<f64>,
        cooling: bool,
    },
    EarlierReset {
        candidates: Vec<Candidate>,
        current_reset: Option<u64>,
    },
    Wake {
        until: Option<u64>,
        stagger: u64,
    },
    Retry {
        stagger: u64,
    },
    Monitor {
        interval: u64,
        verify_in: Option<u64>,
    },
    Sync,
}

// Indexes are one-based. Zero means no switch. The owner filters reserved,
// rejected and incompatible profiles before ranking and rechecks eligibility.
impl Decision {
    pub(super) fn evaluate(&self) -> u64 {
        match *self {
            Self::Select {
                ref candidates,
                threshold,
                prefer,
                exhausted,
                current,
                cooling,
            } => {
                if !exhausted && (cooling || current.is_none_or(|v| v < threshold)) {
                    return 0;
                }
                let best = |ceiling, forced, preference| {
                    rank(candidates, preference, |c| {
                        c.used.filter(|v| {
                            *v < ceiling && (forced || current.is_some_and(|u| u - v >= 10.0))
                        })
                    })
                };
                best(threshold, exhausted, prefer)
                    .or_else(|| {
                        exhausted
                            .then(|| {
                                // Only rate-limited, with room in the last known weekly window.
                                rank(candidates, Prefer::Headroom, |c| {
                                    c.last_known.filter(|v| *v < threshold)
                                })
                                .or_else(|| best(100.0, true, Prefer::Headroom))
                            })
                            .flatten()
                    })
                    .unwrap_or(0)
            }
            Self::EarlierReset {
                ref candidates,
                current_reset,
            } => rank(candidates, Prefer::WeeklyReset, |c| c.used)
                .filter(|i| {
                    candidates[*i as usize - 1]
                        .weekly
                        .is_some_and(|reset| current_reset.is_none_or(|mine| reset < mine))
                })
                .unwrap_or(0),
            Self::Wake { until, stagger } => until.unwrap_or(300).min(300).saturating_add(stagger),
            Self::Retry { stagger } => 6 + stagger % 5,
            Self::Monitor {
                interval,
                verify_in,
            } => verify_in.unwrap_or(interval).clamp(1, interval.max(1)),
            Self::Sync => 30,
        }
    }

    fn accepts(&self, value: u64) -> bool {
        match *self {
            Self::Select {
                ref candidates,
                exhausted,
                threshold,
                current,
                cooling,
                ..
            } => {
                if value == 0 {
                    return true;
                }
                let Ok(index) = usize::try_from(value - 1) else {
                    return false;
                };
                let Some(c) = candidates.get(index) else {
                    return false;
                };
                if !exhausted {
                    return !cooling
                        && current.is_some_and(|u| {
                            u >= threshold && c.used.is_some_and(|v| v < threshold && u - v >= 10.0)
                        });
                }
                // Keep the fallback tiers in the owner. Last-known values are
                // never eligible while a fresh below-threshold candidate exists.
                let fresh = |c: &Candidate| c.used.is_some_and(|v| v < threshold);
                let last = |c: &Candidate| c.last_known.is_some_and(|v| v < threshold);
                if candidates.iter().any(fresh) {
                    fresh(c)
                } else if candidates.iter().any(last) {
                    last(c)
                } else {
                    c.used.is_some_and(|v| v < 100.0)
                }
            }
            Self::EarlierReset {
                ref candidates,
                current_reset,
            } => {
                value == 0
                    || usize::try_from(value - 1)
                        .ok()
                        .and_then(|i| candidates.get(i))
                        .is_some_and(|c| {
                            c.used.is_some()
                                && c.weekly.is_some_and(|reset| {
                                    current_reset.is_none_or(|mine| reset < mine)
                                })
                        })
            }
            Self::Wake { .. } => (1..=330).contains(&value),
            Self::Retry { .. } => (1..=60).contains(&value),
            Self::Monitor {
                interval,
                verify_in,
            } => (1..=interval.min(verify_in.unwrap_or(interval)).max(1)).contains(&value),
            Self::Sync => (1..=30).contains(&value),
        }
    }

    pub(crate) fn decide(&self) -> u64 {
        super::remote(self, |value| self.accepts(value)).unwrap_or_else(|| self.evaluate())
    }
}

fn rank(
    rows: &[Candidate],
    prefer: Prefer,
    used: impl Fn(&Candidate) -> Option<f64>,
) -> Option<u64> {
    rows.iter()
        .enumerate()
        .filter_map(|(i, row)| {
            let reset = (prefer == Prefer::WeeklyReset)
                .then_some(row.weekly)
                .flatten();
            Some((i, (reset.is_none(), reset), used(row)?))
        })
        .min_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.total_cmp(&b.2)))
        .map(|(i, _, _)| i as u64 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(used: f64, weekly: Option<u64>) -> Candidate {
        Candidate {
            used: Some(used),
            last_known: None,
            weekly,
        }
    }

    #[test]
    fn owner_enforces_choice_constraints_independently() {
        let select = |cooling, current, exhausted| Decision::Select {
            candidates: vec![
                candidate(30., None),
                candidate(79., None),
                candidate(81., None),
                candidate(100., None),
            ],
            threshold: 80.,
            prefer: Prefer::Headroom,
            exhausted,
            current,
            cooling,
        };
        let normal = select(false, Some(85.), false);
        assert!(normal.accepts(1));
        for bad in [2, 3, 4, 5, u64::MAX] {
            assert!(!normal.accepts(bad));
        }
        assert!(!select(true, Some(85.), false).accepts(1));
        assert!(!select(false, Some(75.), false).accepts(1));
        assert!(!select(false, None, false).accepts(1));
        assert!(!select(false, None, true).accepts(3));
        let earlier = Decision::EarlierReset {
            candidates: vec![
                candidate(20., Some(1)),
                candidate(20., Some(2)),
                candidate(20., None),
            ],
            current_reset: Some(2),
        };
        assert!(earlier.accepts(1));
        for bad in [2, 3, 4, u64::MAX] {
            assert!(!earlier.accepts(bad));
        }
    }
}
