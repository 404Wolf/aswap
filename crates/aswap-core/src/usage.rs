//! Usage readings and what they say about an account.
//!
//! A [`Usage`] is one parsed usage screen. A [`Cached`] is an account's
//! latest reading with its freshness and any read error, and is what
//! selection, health and the decide rules judge.
use serde::{Deserialize, Serialize};

/// Minutes in a weekly window.
pub const WEEK_MINUTES: u64 = 10_080;
/// A reading older than this many seconds no longer drives selection,
/// unless its `fresh_until` says otherwise.
pub const STALE_AFTER: u64 = 600;

/// One quota window as a usage screen shows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Window {
    /// The kind parser's canonical name, e.g. `session` or `weekly`. Names
    /// are unique within one reading and stable across readings: unverified
    /// limits are matched by name. The account-wide weekly window is named
    /// `weekly`; other weekly windows (per model) get their own names.
    pub name: String,
    /// Percentage points used, 0 to 100.
    pub used_percent: f64,
    /// When the window resets; none when not shown (or not started).
    pub resets_at: Option<u64>,
    pub duration_minutes: Option<u64>,
}
impl Window {
    pub fn is_weekly(&self) -> bool {
        self.duration_minutes == Some(WEEK_MINUTES)
    }
    fn reset_ahead(&self, at: u64) -> bool {
        self.resets_at.is_some_and(|r| r > at)
    }
    fn reset_passed(&self, at: u64) -> bool {
        self.resets_at.is_some_and(|r| r <= at)
    }
}

/// A paid-credit balance, when the screen shows one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credits {
    pub balance: Option<String>,
    pub unlimited: Option<bool>,
}

/// The state of one usage-limit reset credit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CreditStatus {
    Available,
    Redeeming,
    Redeemed,
    Unknown,
}

/// One usage-limit reset credit: redeeming it resets the account's eligible
/// windows. Text is bounded and free of control characters (the kind's
/// parser sees to it).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetCredit {
    /// The provider's id for it, as the action screen names it.
    pub id: String,
    pub status: CreditStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
impl ResetCredit {
    /// Available and not expired at `at`.
    pub fn usable(&self, at: u64) -> bool {
        self.status == CreditStatus::Available && self.expires_at.is_none_or(|e| e > at)
    }
}

/// One parsed usage screen. Parsers produce readings that pass
/// [`Usage::check`] (the window-name contract on [`Window::name`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub windows: Vec<Window>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<Credits>,
    /// How many reset credits the screen says are available, if it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_resets: Option<u64>,
    /// The listed reset credits; none when the screen listed no details
    /// (then availability is unknown, never "none").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_credits: Option<Vec<ResetCredit>>,
}
/// Why a parsed reading breaks the parser contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageError {
    /// A window without a name.
    EmptyName,
    /// Two windows with the same name.
    DuplicateName,
    /// A percentage that is not a number from 0 to 100.
    Percent,
    /// A window named `weekly` whose duration is not a week.
    WeeklyDuration,
}
impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::EmptyName => "window without a name",
            Self::DuplicateName => "duplicate window name",
            Self::Percent => "percentage outside 0 to 100",
            Self::WeeklyDuration => "window named weekly is not a week long",
        })
    }
}
impl std::error::Error for UsageError {}

impl Usage {
    /// Checks the parser contract: every window named, names unique,
    /// percentages from 0 to 100, and `weekly` (if present) a week long.
    pub fn check(&self) -> Result<(), UsageError> {
        for (i, w) in self.windows.iter().enumerate() {
            if w.name.is_empty() {
                return Err(UsageError::EmptyName);
            }
            if self.windows[..i].iter().any(|other| other.name == w.name) {
                return Err(UsageError::DuplicateName);
            }
            if !(0.0..=100.0).contains(&w.used_percent) {
                return Err(UsageError::Percent);
            }
            if w.name == "weekly" && w.duration_minutes != Some(WEEK_MINUTES) {
                return Err(UsageError::WeeklyDuration);
            }
        }
        Ok(())
    }
    /// The highest use across windows; none once any window has passed its
    /// reset (a reset makes the observation obsolete, not evidence of room).
    pub fn used(&self, at: u64) -> Option<f64> {
        if self.windows.iter().any(|w| w.reset_passed(at)) {
            return None;
        }
        self.windows.iter().map(|w| w.used_percent).reduce(f64::max)
    }
    /// The account-wide weekly window with a reset still ahead: the one
    /// named `weekly` if any, else the weekly window resetting soonest.
    pub fn weekly(&self, at: u64) -> Option<&Window> {
        let running = |w: &&Window| w.is_weekly() && w.reset_ahead(at);
        self.windows
            .iter()
            .filter(running)
            .find(|w| w.name == "weekly")
            .or_else(|| {
                self.windows
                    .iter()
                    .filter(running)
                    .min_by_key(|w| w.resets_at)
            })
    }
    /// When the account-wide weekly window resets.
    pub fn weekly_reset(&self, at: u64) -> Option<u64> {
        self.weekly(at).and_then(|w| w.resets_at)
    }
}

/// Why the last read of an account failed, or what holds it. Fixed codes:
/// never a screen, a message or a token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReadError {
    /// The TUI asks for a login: the account needs `aswapd login`.
    NeedsLogin,
    /// A session hit the account's usage limit since the last reading.
    ProviderLimit,
    /// The usage screen matched no known layout.
    ScreenUnrecognized,
    /// The usage steps did not finish in time.
    Timeout,
    /// The TUI could not be started or died.
    HarnessFailed,
}

/// A hard limit seen in an earlier reading but missing from a later one:
/// kept until a reading at least as new shows that window again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnverifiedLimit {
    pub window: Window,
    pub observed_at: u64,
}

/// Why a reading is, or isn't, usable (`usage_reason` in JSON).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reason {
    /// Usable: fresh, with windows, none past its reset.
    Fresh,
    NeverFetched,
    /// The last read failed; see the error.
    Error,
    /// A hard limit seen earlier is missing from the latest reading.
    UnverifiedLimit,
    /// Past the reading's freshness deadline.
    Stale,
    /// A window has passed its reset time since the reading.
    ResetPassed,
    /// The screen showed no windows.
    NoWindows,
}

/// An account's health, for selection and display.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Health {
    /// A fresh reading under 100 %.
    Healthy,
    /// At or over 100 %, held by a session's limit, or an unverified limit.
    Exhausted,
    /// The login is gone; `aswapd login` again.
    NeedsLogin,
    /// No usable reading: stale, failed or never read.
    Stale,
}

/// An account's latest reading.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cached {
    pub usage: Usage,
    /// When the reading was taken; 0 when never.
    pub fetched_at: u64,
    /// Until when the reading counts as fresh; none means
    /// `fetched_at + STALE_AFTER`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fresh_until: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ReadError>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unverified_limits: Vec<UnverifiedLimit>,
}
impl Cached {
    /// The reading that replaces `self` after a successful read at `at`,
    /// fresh for `fresh_for` seconds (at least [`STALE_AFTER`]). A hard
    /// limit in `self` that the new reading does not show again is kept as
    /// unverified, so neither a partial screen nor a replayed older one
    /// clears it.
    pub fn observed(&self, usage: Usage, at: u64, fresh_for: u64) -> Self {
        let mut next = Self {
            usage,
            fetched_at: at,
            fresh_until: Some(at.saturating_add(fresh_for.max(STALE_AFTER))),
            error: None,
            unverified_limits: Vec::new(),
        };
        next.preserve_limits(self);
        next
    }
    /// The reading after a failed read: the last reading stays, marked
    /// with the error (so it is no longer used).
    pub fn failed(&self, error: ReadError) -> Self {
        Self {
            error: Some(error),
            ..self.clone()
        }
    }

    fn stale(&self, at: u64) -> bool {
        at > self
            .fresh_until
            .unwrap_or_else(|| self.fetched_at.saturating_add(STALE_AFTER))
    }
    /// The highest use, when the reading is usable at `at` (exactly when
    /// [`Cached::reason`] is [`Reason::Fresh`]).
    pub fn used(&self, at: u64) -> Option<f64> {
        if self.error.is_some() || !self.unverified_limits.is_empty() || self.stale(at) {
            None
        } else {
            self.usage.used(at)
        }
    }
    pub fn reason(&self, at: u64) -> Reason {
        if self.error.is_some() {
            Reason::Error
        } else if self.fetched_at == 0 {
            Reason::NeverFetched
        } else if !self.unverified_limits.is_empty() {
            Reason::UnverifiedLimit
        } else if self.stale(at) {
            Reason::Stale
        } else if self.usage.windows.iter().any(|w| w.reset_passed(at)) {
            Reason::ResetPassed
        } else if self.usage.windows.is_empty() {
            Reason::NoWindows
        } else {
            Reason::Fresh
        }
    }
    /// Seconds since the reading; none if there never was one.
    pub fn age(&self, at: u64) -> Option<u64> {
        (self.fetched_at != 0).then(|| at.saturating_sub(self.fetched_at))
    }
    pub fn health(&self, at: u64) -> Health {
        if self.error == Some(ReadError::NeedsLogin) {
            return Health::NeedsLogin;
        }
        if !self.unverified_limits.is_empty()
            || self.error == Some(ReadError::ProviderLimit)
            || self.used(at).is_some_and(|v| v >= 100.0)
        {
            return Health::Exhausted;
        }
        if self.used(at).is_none() {
            return Health::Stale;
        }
        Health::Healthy
    }
    /// Known exhausted or unusable now: exhausted, or its login is gone.
    pub fn unusable(&self, at: u64) -> bool {
        matches!(self.health(at), Health::Exhausted | Health::NeedsLogin)
    }
    /// Whether a usage limit holds the account, and until when if known.
    /// A session's limit without a known exhausted window has an unknown end.
    pub fn limit_block(&self, at: u64) -> Option<Option<u64>> {
        let exhausted: Vec<&Window> = self
            .usage
            .windows
            .iter()
            .filter(|w| w.used_percent >= 100.0)
            .chain(self.unverified_limits.iter().map(|l| &l.window))
            .filter(|w| !w.reset_passed(at))
            .collect();
        if exhausted.is_empty() && self.error != Some(ReadError::ProviderLimit) {
            return None;
        }
        let known = exhausted.iter().all(|w| w.resets_at.is_some());
        Some(
            known
                .then(|| exhausted.iter().filter_map(|w| w.resets_at).max())
                .flatten(),
        )
    }
    /// Every reset time this reading knows of.
    pub fn reset_times(&self) -> impl Iterator<Item = u64> + '_ {
        self.usage
            .windows
            .iter()
            .chain(self.unverified_limits.iter().map(|l| &l.window))
            .filter_map(|w| w.resets_at)
    }

    fn preserve_limits(&mut self, old: &Self) {
        let carried = old
            .unverified_limits
            .iter()
            .map(|l| (&l.window, l.observed_at))
            .chain(
                old.usage
                    .windows
                    .iter()
                    .filter(|w| w.used_percent >= 100.0)
                    .map(|w| (w, old.fetched_at)),
            );
        for (window, observed_at) in carried {
            let shown = self.fetched_at >= observed_at
                && self.usage.windows.iter().any(|w| {
                    w.name == window.name && w.resets_at.is_none_or(|r| r > self.fetched_at)
                });
            if shown {
                continue;
            }
            let limit = UnverifiedLimit {
                window: window.clone(),
                observed_at,
            };
            match self
                .unverified_limits
                .iter_mut()
                .find(|kept| kept.window.name == window.name)
            {
                Some(kept) if kept.observed_at < observed_at => *kept = limit,
                Some(_) => {}
                None => self.unverified_limits.push(limit),
            }
        }
    }
}

#[cfg(test)]
mod tests;
