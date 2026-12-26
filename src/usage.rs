use crate::{
    Error, Result, Safe, now,
    provider::Provider,
    store::{self, Account, Prefer, Store},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::mpsc,
    time::Duration,
};

pub const TTL: u64 = 180;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Window {
    pub name: String,
    pub used_percent: f64,
    pub resets_at: Option<u64>,
    pub duration_minutes: Option<u64>,
    /// Codex slot index, used to identify windows previously seen without a duration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_slot: Option<u8>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Usage {
    #[serde(deserialize_with = "deserialize_windows")]
    pub windows: Vec<Window>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<Credits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_usage_resets: Option<u64>,
    /// Codex usage-limit reset credits as the app-server lists them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reset_credits: Vec<ResetCredit>,
    /// Whether the read listed credit details (`credits` was an array). When
    /// only the count is known (`credits` null), or the cache predates this
    /// field, availability stays unknown rather than "none".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset_credits_listed: bool,
    /// Codex's `ordinaryUsageAllowed`, the backend's permission for ordinary
    /// usage (see [`OrdinaryUsage`]).
    #[serde(default, skip_serializing_if = "OrdinaryUsage::not_reported")]
    pub ordinary_usage: OrdinaryUsage,
}
/// Codex's `ordinaryUsageAllowed` (app-server protocol v2): the backend's
/// permission for ordinary included usage. Upstream: "Null means
/// unavailable; clients must not infer recovery from percentages or reset
/// times." Older Codex versions don't report it at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OrdinaryUsage {
    /// The read has no such field: an older Codex. Percentages decide.
    #[default]
    NotReported,
    /// Reported as null: permission unknown.
    Unknown,
    Allowed,
    Denied,
}
impl OrdinaryUsage {
    fn not_reported(&self) -> bool {
        *self == Self::NotReported
    }
    pub fn from_read(v: &Value) -> Self {
        match v.get("ordinaryUsageAllowed") {
            None => Self::NotReported,
            Some(Value::Bool(true)) => Self::Allowed,
            Some(Value::Bool(false)) => Self::Denied,
            Some(_) => Self::Unknown,
        }
    }
    /// Whether this reading may count as recovered usage: not denied, and
    /// not unknown on a Codex that reports the permission.
    pub fn permits_recovery(self) -> bool {
        matches!(self, Self::NotReported | Self::Allowed)
    }
}
/// One Codex usage-limit reset credit. Redeeming it resets the account's
/// eligible windows (5-hour and weekly together); it is an earned, expiring
/// allowance. Text fields are bounded and stripped of control characters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetCredit {
    /// Opaque backend identifier, passed back when redeeming.
    pub id: String,
    /// `available`, `redeeming`, `redeemed` or `unknown`.
    pub status: String,
    /// `codexRateLimits` or `unknown`.
    pub reset_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
impl ResetCredit {
    pub fn available(&self) -> bool {
        self.status == "available" && self.reset_type == "codexRateLimits"
    }
}
const MAX_RESET_CREDITS: usize = 16;
fn bounded_text(value: Option<&Value>) -> Option<String> {
    let text: String = value?
        .as_str()?
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}
fn parse_reset_credit(v: &Value) -> Option<ResetCredit> {
    let id = v.get("id")?.as_str()?;
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    {
        return None;
    }
    let known = |key: &str, values: &[&str]| {
        let value = v.get(key).and_then(Value::as_str).unwrap_or("");
        if values.contains(&value) {
            value
        } else {
            "unknown"
        }
        .to_owned()
    };
    Some(ResetCredit {
        id: id.to_owned(),
        status: known("status", &["available", "redeeming", "redeemed"]),
        reset_type: known("resetType", &["codexRateLimits"]),
        expires_at: v.get("expiresAt").and_then(Value::as_u64),
        title: bounded_text(v.get("title")),
        description: bounded_text(v.get("description")),
    })
}
pub fn parse_reset_credits(v: &Value) -> Vec<ResetCredit> {
    v.pointer("/rateLimitResetCredits/credits")
        .and_then(Value::as_array)
        .map(|credits| {
            credits
                .iter()
                .take(MAX_RESET_CREDITS)
                .filter_map(parse_reset_credit)
                .collect()
        })
        .unwrap_or_default()
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Credits {
    pub balance: Option<String>,
    pub unlimited: Option<bool>,
    // The current RPC does not expose reload settings. Never infer from balance.
    pub automatic_reload: Option<bool>,
}
fn codex_window_name(duration: Option<u64>) -> String {
    match duration {
        Some(300) => "session".into(),
        Some(10080) => "weekly".into(),
        Some(n) => format!("window_{n}m"),
        None => "quota".into(),
    }
}
fn deserialize_windows<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<Window>, D::Error> {
    let mut windows = Vec::<Window>::deserialize(deserializer)?;
    // Upgrade older caches before either JSON or terminal output can expose slot names.
    for w in &mut windows {
        if matches!(w.name.as_str(), "primary" | "secondary") {
            w.codex_slot = Some(u8::from(w.name == "secondary"));
            w.name = codex_window_name(w.duration_minutes);
        }
    }
    // agy caches written before parse_agy knew agy's epoch for an unstarted
    // window: upgrade them as parse_agy reads a fresh answer. Only agy's own
    // bucket ids; Claude and Codex windows are left as stored.
    windows.retain_mut(|w| {
        let unstarted = crate::agy::bucket_family(&w.name).is_some()
            && w.resets_at.is_some_and(|at| at < AGY_UNSTARTED_BEFORE);
        if unstarted {
            w.resets_at = None;
        }
        !(unstarted && w.used_percent >= 100.0)
    });
    Ok(windows)
}
/// A reading older than this many seconds no longer drives selection.
pub const STALE_AFTER: u64 = 600;

/// Why a cached reading is or isn't usable (`usage_reason` in the JSON).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reason {
    /// Usable: fresh, with windows, none past its reset.
    Fresh,
    /// No reading yet.
    NeverFetched,
    /// The last attempt failed; see `usage_error`.
    Error,
    /// A hard limit seen earlier is missing from the latest reading.
    UnverifiedLimit,
    /// Past its successful reading's freshness deadline.
    Stale,
    /// A window has passed its reset time since the reading.
    ResetPassed,
    /// The provider reported no windows.
    NoWindows,
}

impl Usage {
    pub fn used(&self, at: u64) -> Option<f64> {
        // A reset makes observations obsolete, not evidence of an empty account.
        if self
            .windows
            .iter()
            .any(|w| w.resets_at.is_some_and(|r| r <= at))
        {
            return None;
        }
        // Where Codex reports the backend's permission it decides: denied is
        // out of usage whatever the percentages say, and unknown (null) is
        // not a usable reading (upstream: "clients must not infer recovery
        // from percentages or reset times").
        match self.ordinary_usage {
            OrdinaryUsage::Denied => Some(100.0),
            OrdinaryUsage::Unknown => None,
            OrdinaryUsage::Allowed | OrdinaryUsage::NotReported => {
                self.windows.iter().map(|w| w.used_percent).reduce(f64::max)
            }
        }
    }
    /// When the account-wide weekly window resets; model-specific weekly
    /// windows only stand in when no account-wide one was observed.
    pub fn weekly_reset(&self, at: u64) -> Option<u64> {
        self.weekly(at).and_then(|w| w.resets_at)
    }
    /// The account-wide weekly window with a reset still ahead.
    pub fn weekly(&self, at: u64) -> Option<&Window> {
        let weekly =
            |w: &&Window| w.duration_minutes == Some(10080) && w.resets_at.is_some_and(|r| r > at);
        self.windows
            .iter()
            .filter(weekly)
            .find(|w| matches!(w.name.as_str(), "seven_day" | "weekly"))
            .or_else(|| {
                self.windows
                    .iter()
                    .filter(weekly)
                    .min_by_key(|w| w.resets_at)
            })
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Cached {
    pub http_status: Option<u16>,
    pub retry_after: Option<u64>,
    pub last_attempt: u64,
    pub usage: Usage,
    pub fetched_at: u64,
    /// Successful observations stay usable for the configured poll interval.
    /// Old caches retain the original STALE_AFTER freshness allowance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fresh_until: Option<u64>,
    pub next_poll_at: u64,
    pub failures: u32,
    pub error: Option<String>,
    /// Previously exhausted windows missing from the latest usable observation.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unverified_limits: Vec<UnverifiedLimit>,
    /// For an auth failure: a short hash of the login it was answered for
    /// (never the login), so a changed login clears it and the same one
    /// keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_digest: Option<String>,
    /// Until when the usage endpoint's last 429 asked to wait, whatever
    /// error the row shows since (a sticky auth failure, a failed renewal).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub usage_retry_until: u64,
    /// The login changed after an auth failure: the next read is due at
    /// once, floor or not.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub login_changed: bool,
}
fn is_zero(n: &u64) -> bool {
    *n == 0
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UnverifiedLimit {
    Observed { window: Window, observed_at: u64 },
    Legacy(Window),
}
impl UnverifiedLimit {
    pub(crate) fn window(&self) -> &Window {
        match self {
            Self::Observed { window, .. } | Self::Legacy(window) => window,
        }
    }

    fn observed_at(&self, fetched_at: u64) -> u64 {
        match self {
            Self::Observed { observed_at, .. } => *observed_at,
            // A flat limit predates this cache's latest successful poll. Use
            // that later timestamp as a conservative lower bound for clearing it.
            Self::Legacy(_) => fetched_at,
        }
    }
}

/// Explicit health state for an account's cached quota/auth observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccountHealth {
    /// Fresh reading below the configured switch threshold.
    Healthy,
    /// Fresh reading at or above 100%, or live `provider-limit` / unverified limit.
    Exhausted,
    /// Credentials expired or rejected (`http-401`).
    AuthExpired,
    /// Usage endpoint rate-limited (`http-429`) without a live provider limit.
    RateLimited,
    /// Cached reading is stale (e.g. multi-day stale cache) or has another fetch error.
    Stale,
}

impl Cached {
    fn stale(&self, at: u64) -> bool {
        at > self
            .fresh_until
            .unwrap_or_else(|| self.fetched_at.saturating_add(STALE_AFTER))
    }

    pub fn diagnostic(&self) -> Option<serde_json::Value> {
        let error = self.error.as_deref()?;
        let class = match error {
            "http-401" | "refresh-http-401" => "expired-or-invalid-token",
            "http-403" | "refresh-http-403" => "forbidden",
            "http-429" | "refresh-http-429" => "rate-limited",
            "network" => "network",
            "codex-rpc-unavailable" => "codex-rpc-unavailable",
            "codex-rpc-start-failed" => "codex-rpc-start-failed",
            "codex-rpc-timeout" => "codex-rpc-timeout",
            "codex-rpc-error" => "codex-rpc-error",
            "codex-rpc-unsupported" => "codex-rpc-unsupported",
            "provider-limit" => "provider-limit",
            "refresh-invalid-grant" => "refresh-invalid-grant",
            "refresh-owner-required" => "refresh-owner-required",
            "refresh-invalid-response" => "refresh-invalid-response",
            "sync-unavailable" => "sync-unavailable",
            "owner-profile-missing" => "owner-profile-missing",
            "claude-login-expired" => "claude-login-expired",
            "claude-access-stale" => "claude-access-stale",
            "claude-cli-start-failed" => "claude-cli-start-failed",
            "claude-cli-timeout" => "claude-cli-timeout",
            "claude-cli-failed" => "claude-cli-failed",
            "claude-usage-no-windows" => "claude-usage-no-windows",
            "claude-usage-invalid-response" => "claude-usage-invalid-response",
            "claude-usage-unavailable" => "claude-usage-unavailable",
            "claude-usage-setup-failed" => "claude-usage-setup-failed",
            "claude-usage-output-failed" => "claude-usage-output-failed",
            "agy-usage-access-expired" => "agy-usage-access-expired",
            "agy-usage-access-stale" => "agy-usage-access-stale",
            "agy-refresh-unavailable" => "agy-refresh-unavailable",
            "agy-refresh-invalid-grant" => "agy-refresh-invalid-grant",
            "agy-usage-auth-unavailable" => "agy-usage-auth-unavailable",
            "agy-usage-unsupported-version" => "agy-usage-unsupported-version",
            "agy-usage-no-windows" => "agy-usage-no-windows",
            "agy-usage-invalid-response" => "agy-usage-invalid-response",
            // The quota command itself failed (it never answered): named,
            // so status says which, never a bare usage-unavailable.
            "agy-usage-command-failed" => "agy-usage-command-failed",
            "agy-usage-timeout" => "agy-usage-timeout",
            "agy-usage-start-failed" => "agy-usage-start-failed",
            "agy-usage-process-failed" => "agy-usage-process-failed",
            "agy-usage-output-failed" => "agy-usage-output-failed",
            "agy-usage-setup-failed" => "agy-usage-setup-failed",
            "http-error" | "usage-http-error" | "refresh-http-error" => "http-error",
            _ => "usage-unavailable",
        };
        let status = self
            .http_status
            .filter(|s| (100..600).contains(s))
            .or(match error {
                "http-401" => Some(401),
                "http-403" => Some(403),
                "http-429" => Some(429),
                _ => None,
            });
        Some(
            serde_json::json!({"class":class,"http_status":status,"retry_after_seconds":self.retry_after,"source":if error.starts_with("refresh-"){"oauth-refresh"}else if error.starts_with("codex-"){"codex-app-server"}else if error.starts_with("claude-cli-"){"claude-cli"}else{"usage"}}),
        )
    }
    /// Whether this cached reading represents an expired or revoked login
    /// (independent of wall clock).
    pub fn is_auth_expired(&self) -> bool {
        (self.error.is_some() && self.http_status == Some(401))
            || self.error.as_deref().is_some_and(|e| {
                matches!(
                    e,
                    "http-401"
                        | "refresh-http-401"
                        | "refresh-invalid-grant"
                        | "claude-login-expired"
                        | "agy-refresh-invalid-grant"
                        | "agy-usage-access-expired"
                        | "agy-usage-auth-unavailable"
                )
            })
    }
    /// Classify this account's health at `at` for selection and observability.
    pub fn health(&self, at: u64) -> AccountHealth {
        if self.is_auth_expired() {
            return AccountHealth::AuthExpired;
        }
        if !self.unverified_limits.is_empty()
            || self.error.as_deref() == Some("provider-limit")
            || self.used(at).is_some_and(|v| v >= 100.0)
        {
            return AccountHealth::Exhausted;
        }
        if usage_rate_limited(self) {
            return AccountHealth::RateLimited;
        }
        if self.error.is_some() || self.stale(at) || self.used(at).is_none() {
            return AccountHealth::Stale;
        }
        AccountHealth::Healthy
    }

    /// Whether this account is known to be exhausted or unusable right now
    /// (exhausted quota, unverified limit, live `provider-limit` from a running
    /// session, or expired/rejected `http-401` credentials).
    pub fn is_exhausted_or_unusable(&self, at: u64) -> bool {
        matches!(
            self.health(at),
            AccountHealth::Exhausted | AccountHealth::AuthExpired
        )
    }

    pub fn used(&self, at: u64) -> Option<f64> {
        if self.error.is_some() || !self.unverified_limits.is_empty() || self.stale(at) {
            None
        } else {
            self.usage.used(at)
        }
    }
    /// Why this reading is, or isn't, usable at `at`: exactly when it is
    /// [`Reason::Fresh`] does [`Cached::used`] return a value.
    pub fn reason(&self, at: u64) -> Reason {
        if self.error.is_some() {
            Reason::Error
        } else if self.fetched_at == 0 {
            Reason::NeverFetched
        } else if !self.unverified_limits.is_empty() {
            Reason::UnverifiedLimit
        } else if self.stale(at) {
            Reason::Stale
        } else if self
            .usage
            .windows
            .iter()
            .any(|w| w.resets_at.is_some_and(|r| r <= at))
        {
            Reason::ResetPassed
        } else if self.usage.windows.is_empty() {
            Reason::NoWindows
        } else {
            Reason::Fresh
        }
    }
    /// Seconds since the reading was fetched; none if it never was.
    pub fn age(&self, at: u64) -> Option<u64> {
        (self.fetched_at != 0).then(|| at.saturating_sub(self.fetched_at))
    }

    /// Whether this account is held by a usage limit, and until when if the
    /// provider said. A recorded provider limit without a known exhausted
    /// window is blocked with an unknown end.
    pub fn limit_block(&self, at: u64) -> Option<Option<u64>> {
        let exhausted: Vec<&Window> = self
            .usage
            .windows
            .iter()
            .filter(|w| w.used_percent >= 100.0)
            .chain(self.unverified_limits.iter().map(UnverifiedLimit::window))
            .filter(|w| w.resets_at.is_none_or(|r| r > at))
            .collect();
        if exhausted.is_empty() && self.error.as_deref() != Some("provider-limit") {
            return None;
        }
        let known = exhausted.iter().all(|w| w.resets_at.is_some());
        Some(
            known
                .then(|| exhausted.iter().filter_map(|w| w.resets_at).max())
                .flatten(),
        )
    }

    pub fn reset_times(&self) -> impl Iterator<Item = u64> + '_ {
        self.usage
            .windows
            .iter()
            .chain(self.unverified_limits.iter().map(UnverifiedLimit::window))
            .filter_map(|window| window.resets_at)
    }

    /// Preserve a locally observed live `http-401` across an owner sync packet
    /// that delivered the exact same credentials unless the owner's snapshot is
    /// a strictly newer successful reading (or is already auth-expired itself).
    pub fn preserve_auth_expired(&mut self, old: &Self) {
        if !self.is_auth_expired()
            && old.error.as_deref() == Some("http-401")
            && !(self.error.is_none() && self.fetched_at > old.last_attempt)
        {
            self.error = old.error.clone();
            self.http_status = old.http_status.or(Some(401));
            self.auth_digest = old.auth_digest.clone();
            self.last_attempt = self.last_attempt.max(old.last_attempt);
            self.next_poll_at = self.next_poll_at.max(old.next_poll_at);
        }
    }

    // A successful poll can omit a window. Keep its hard limit separate from
    // the new measurements so neither a partial poll nor time passing clears it.
    pub(crate) fn preserve_limits(&mut self, old: &Self) {
        for (window, observed_at) in old
            .unverified_limits
            .iter()
            .map(|limit| (limit.window(), limit.observed_at(old.fetched_at)))
            .chain(
                old.usage
                    .windows
                    .iter()
                    .filter(|w| w.used_percent >= 100.0)
                    .map(|window| (window, old.fetched_at)),
            )
        {
            let current = |w: &&Window| w.resets_at.is_none_or(|r| r > self.fetched_at);
            let matching = |w: &Window| {
                w.name == window.name
                    && (window.name != "quota" || w.codex_slot == window.codex_slot)
            };
            let mut windows = self.usage.windows.iter().filter(current);
            let observed = self.fetched_at >= observed_at
                && if window.name == "quota" {
                    // A durationally anonymous Codex window can be verified in
                    // its own slot or by a fresh reading covering both slots.
                    windows
                        .clone()
                        .any(|w| window.codex_slot.is_some() && w.codex_slot == window.codex_slot)
                        || windows.nth(1).is_some()
                } else {
                    windows.any(matching)
                };
            if observed {
                continue;
            }
            let limit = UnverifiedLimit::Observed {
                window: window.clone(),
                observed_at,
            };
            match self
                .unverified_limits
                .iter_mut()
                .find(|retained| matching(retained.window()))
            {
                Some(retained) if retained.observed_at(self.fetched_at) < observed_at => {
                    *retained = limit;
                }
                Some(_) => (),
                None => self.unverified_limits.push(limit),
            }
        }
    }
}
fn percent(value: Option<&Value>) -> Result<f64> {
    let p = value
        .and_then(Value::as_f64)
        .ok_or(Error("invalid usage percentage; response redacted"))?;
    if !p.is_finite() || !(0.0..=100.0).contains(&p) {
        return Err(Error("usage percentage outside valid range"));
    }
    Ok(p)
}
pub fn parse_claude(v: &Value) -> Result<Usage> {
    let mut windows = Vec::new();
    for key in [
        "five_hour",
        "seven_day",
        "seven_day_opus",
        "seven_day_sonnet",
    ] {
        if let Some(w) = v.get(key).filter(|w| !w.is_null()) {
            let resets_at = w
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .and_then(|d| u64::try_from(d.timestamp()).ok());
            windows.push(Window {
                name: key.to_owned(),
                used_percent: percent(w.get("utilization"))?,
                resets_at,
                duration_minutes: Some(if key == "five_hour" { 300 } else { 10080 }),
                codex_slot: None,
            });
        }
    }
    if windows.is_empty() {
        return Err(Error("no supported Claude usage windows"));
    }
    Ok(Usage {
        windows,
        ..Default::default()
    })
}
/// Reset times before 2000-01-01 mark an agy window that has not started.
const AGY_UNSTARTED_BEFORE: u64 = 946_684_800;
fn parse_agy(v: &Value) -> std::result::Result<Usage, Failure> {
    let invalid = || Failure::new("agy-usage-invalid-response");
    if v["status"].as_str() != Some("SUCCESS")
        || v["conversation_id"].as_str() != Some("")
        || v["num_turns"].as_u64() != Some(0)
        || v["command"]["name"].as_str() != Some("usage")
    {
        return Err(invalid());
    }
    let groups = v["command"]["data"]["groups"]
        .as_array()
        .ok_or_else(invalid)?;
    let mut windows = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for group in groups {
        for bucket in group["buckets"].as_array().ok_or_else(invalid)? {
            let id = bucket["id"].as_str().ok_or_else(invalid)?;
            if id.is_empty()
                || id.len() > 128
                || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                || !seen.insert(id)
            {
                return Err(invalid());
            }
            match bucket.get("disabled").and_then(Value::as_bool) {
                Some(true) => continue,
                Some(false) => (),
                None if bucket.get("disabled").is_some() => return Err(invalid()),
                None => (),
            }
            let remaining = bucket["remaining_fraction"]
                .as_f64()
                .filter(|fraction| (0.0..=1.0).contains(fraction))
                .ok_or_else(invalid)?;
            let resets_at = match bucket.get("reset_time") {
                None | Some(Value::Null) => None,
                Some(time) => match time.as_str() {
                    Some("") => None,
                    Some(time) => Some(
                        chrono::DateTime::parse_from_rfc3339(time)
                            .ok()
                            .and_then(|d| u64::try_from(d.timestamp()).ok())
                            .ok_or_else(invalid)?,
                    ),
                    None => return Err(invalid()),
                },
            };
            // An unused bucket's window has not started: agy reports its
            // reset as the Unix epoch. It is not a reset that already passed.
            let unstarted = resets_at.is_some_and(|at| at < AGY_UNSTARTED_BEFORE);
            let resets_at = resets_at.filter(|_| !unstarted);
            // Unstarted yet empty says nothing usable (no reset to wait for):
            // leave it out rather than block the account "until no reset".
            if unstarted && remaining <= 0.0 {
                continue;
            }
            let duration_minutes = match bucket["window"].as_str() {
                Some("5h") => Some(300),
                Some("weekly") => Some(10080),
                Some(_) => None,
                None => return Err(invalid()),
            };
            windows.push(Window {
                name: id.to_owned(),
                used_percent: (1.0 - remaining) * 100.0,
                resets_at,
                duration_minutes,
                codex_slot: None,
            });
        }
    }
    if windows.is_empty() {
        return Err(Failure::new("agy-usage-no-windows"));
    }
    Ok(Usage {
        windows,
        ..Default::default()
    })
}
pub fn parse_codex(v: &Value) -> Result<Usage> {
    let mut windows = Vec::new();
    // The standard codex bucket is comparable across profiles. Do not mix
    // unrelated model buckets into the account-selection metric.
    let bucket = v
        .pointer("/rateLimitsByLimitId/codex")
        .or_else(|| v.get("rateLimits"));
    if let Some(bucket) = bucket {
        for (slot, key) in [(0, "primary"), (1, "secondary")] {
            if let Some(w) = bucket.get(key).filter(|w| !w.is_null()) {
                let duration_minutes = w.get("windowDurationMins").and_then(Value::as_u64);
                windows.push(Window {
                    name: codex_window_name(duration_minutes),
                    used_percent: percent(w.get("usedPercent"))?,
                    resets_at: w.get("resetsAt").and_then(Value::as_u64),
                    duration_minutes,
                    codex_slot: Some(slot),
                });
            }
        }
    }
    let credits = bucket
        .and_then(|b| b.get("credits"))
        .filter(|c| c.is_object())
        .map(|c| Credits {
            // Only a bounded decimal balance is user-visible; never forward arbitrary RPC text.
            balance: c
                .get("balance")
                .and_then(Value::as_str)
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 40
                        && s.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                        && s.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0)
                })
                .map(str::to_owned),
            unlimited: c.get("unlimited").and_then(Value::as_bool),
            automatic_reload: None,
        });
    let available_usage_resets = v
        .pointer("/rateLimitResetCredits/availableCount")
        .and_then(Value::as_u64);
    Ok(Usage {
        windows,
        credits,
        available_usage_resets,
        reset_credits: parse_reset_credits(v),
        reset_credits_listed: v
            .pointer("/rateLimitResetCredits/credits")
            .is_some_and(Value::is_array),
        ordinary_usage: OrdinaryUsage::from_read(v),
    })
}
#[derive(Clone, Copy, Debug)]
pub struct Failure {
    pub status: Option<u16>,
    pub kind: &'static str,
    pub retry_after: u64,
}
impl Failure {
    pub fn new(kind: &'static str) -> Self {
        Self {
            status: None,
            kind,
            retry_after: 0,
        }
    }
    pub fn http(status: u16, retry_after: u64) -> Self {
        Self {
            status: Some(status),
            retry_after,
            kind: match status {
                401 => "http-401",
                403 => "http-403",
                429 => "http-429",
                _ => "http-error",
            },
        }
    }
    pub(crate) fn unavailable() -> Self {
        Self {
            status: None,
            kind: "usage-unavailable",
            retry_after: 0,
        }
    }
}
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        if let Ok(pgid) = libc::pid_t::try_from(self.0.id())
            && pgid > 0
        {
            // SAFETY: `self.0` has not been waited/reaped yet, so its PGID
            // (established via `setsid()` in `pre_exec`) cannot be recycled.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
/// Bounded stdio JSON-RPC client. Child stderr and RPC errors are never exposed.
pub fn codex_rpc(profile: &Path) -> Result<Value> {
    codex_rpc_inner(
        profile,
        &std::cell::Cell::new(Failure::new("codex-rpc-unavailable")),
    )
}
fn codex_rpc_inner(profile: &Path, diagnostic: &std::cell::Cell<Failure>) -> Result<Value> {
    codex_request(
        profile,
        diagnostic,
        &[],
        "account/rateLimits/read",
        serde_json::json!({}),
    )
}
/// Shared bounded RPC transport. Responses and provider stderr never enter errors.
pub(crate) fn codex_request(
    profile: &Path,
    diagnostic: &std::cell::Cell<Failure>,
    overrides: &[String],
    method: &str,
    params: Value,
) -> Result<Value> {
    codex_request_within(
        profile,
        diagnostic,
        overrides,
        method,
        params,
        Duration::from_secs(10),
    )
}
/// `codex_request` with its own per-response deadline.
pub(crate) fn codex_request_within(
    profile: &Path,
    diagnostic: &std::cell::Cell<Failure>,
    overrides: &[String],
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    let mut command = Provider::Codex.command(profile);
    command.args(overrides);
    {
        use std::os::unix::process::CommandExt;
        let parent = unsafe { libc::getpid() };
        // SAFETY: `setsid`, `prctl`, `getppid`, and `_exit` are async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }
    let mut child = Process(
        command
            .args(["app-server", "--listen", "stdio://"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .safe("cannot start Codex app-server")?,
    );
    let mut input = child
        .0
        .stdin
        .take()
        .ok_or(Error("missing app-server input"))?;
    let output = child
        .0
        .stdout
        .take()
        .ok_or(Error("missing app-server output"))?;
    let (tx, rx) = mpsc::sync_channel(32);
    let reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(output);
        loop {
            let mut line = Vec::new();
            match reader
                .by_ref()
                .take(1024 * 1024 + 1)
                .read_until(b'\n', &mut line)
            {
                Ok(0) | Err(_) => break,
                Ok(_) if line.len() > 1024 * 1024 => break,
                _ => {}
            }
            if let Ok(v) = serde_json::from_slice::<Value>(&line)
                && tx.try_send(v).is_err()
            {
                break;
            }
        }
    });
    let result = (|| {
        let send = |input: &mut std::process::ChildStdin, v: Value| -> Result<()> {
            writeln!(input, "{v}").safe("app-server write failed")?;
            input.flush().safe("app-server flush failed")
        };
        let receive = |id: u64| -> Result<Value> {
            let deadline = std::time::Instant::now() + timeout;
            for _ in 0..128 {
                let remain = deadline.saturating_duration_since(std::time::Instant::now());
                let v = rx
                    .recv_timeout(remain)
                    .safe("app-server response timed out or disconnected")?;
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    if v.get("error").is_some() {
                        let error = &v["error"];
                        let status = [
                            "/data/http_status",
                            "/data/httpStatus",
                            "/data/status",
                            "/data/statusCode",
                        ]
                        .iter()
                        .find_map(|p| {
                            error
                                .pointer(p)
                                .and_then(Value::as_u64)
                                .and_then(|n| u16::try_from(n).ok())
                        });
                        let status = status.or_else(|| {
                            let message =
                                error.get("message").and_then(Value::as_str).unwrap_or("");
                            [
                                (401, ["HTTP 401", "401 Unauthorized", "status code: 401"]),
                                (403, ["HTTP 403", "403 Forbidden", "status code: 403"]),
                                (
                                    429,
                                    ["HTTP 429", "429 Too Many Requests", "status code: 429"],
                                ),
                            ]
                            .into_iter()
                            .find_map(|(code, markers)| {
                                markers.iter().any(|m| message.contains(m)).then_some(code)
                            })
                        });
                        let retry = error
                            .pointer("/data/retryAfter")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        diagnostic.set(if let Some(status) = status {
                            Failure::http(status, retry)
                        } else {
                            Failure::new("codex-rpc-error")
                        });
                    }
                    return v
                        .get("result")
                        .cloned()
                        .ok_or(Error("app-server request failed; details redacted"));
                }
            }
            Err(Error("too many app-server notifications"))
        };
        send(
            &mut input,
            serde_json::json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"aswap","version":env!("CARGO_PKG_VERSION")}}}),
        )?;
        receive(1)?;
        send(
            &mut input,
            serde_json::json!({"method":"initialized","params":{}}),
        )?;
        send(
            &mut input,
            serde_json::json!({"id":2,"method":method,"params":params}),
        )?;
        receive(2)
    })();
    drop(input);
    drop(child);
    let _ = reader.join();
    result
}
pub fn fetch(account: &Account, profile: &Path) -> std::result::Result<Usage, Failure> {
    fetch_with_agy_program(account, profile, None)
}
fn fetch_with_agy_program(
    account: &Account,
    profile: &Path,
    agy_program: Option<&Path>,
) -> std::result::Result<Usage, Failure> {
    if account.provider == Provider::Agy {
        return parse_agy(&crate::agy::quota_response(profile, now(), agy_program)?);
    }
    if account.provider == Provider::Codex {
        let diagnostic = std::cell::Cell::new(Failure::new("codex-rpc-unavailable"));
        let result = access_only_home(account, profile)
            .and_then(|home| codex_rpc_inner(home.path(), &diagnostic));
        return result.and_then(|v| parse_codex(&v)).map_err(|e| {
            let mut failure = diagnostic.get();
            if e.0 == "cannot start Codex app-server" {
                failure.kind = "codex-rpc-start-failed";
            } else if e.0 == "app-server response timed out or disconnected" {
                failure.kind = "codex-rpc-timeout";
            }
            failure
        });
    }
    crate::claude_usage::fetch_claude(profile)
}
/// A temporary Codex home holding only the profile's access token: an
/// app-server started there cannot rotate auth behind a running CLI.
pub(crate) fn access_only_home(account: &Account, profile: &Path) -> Result<tempfile::TempDir> {
    let temporary = tempfile::tempdir().safe("cannot prepare usage auth")?;
    let auth: Value = store::json_read(&profile.join(account.provider.auth_file()))?;
    store::json_write(
        &temporary.path().join(account.provider.auth_file()),
        &crate::refresh::access_only(account.provider, &auth),
    )?;
    Ok(temporary)
}
pub fn parse_retry_after(header: Option<&str>, at: u64) -> u64 {
    header
        .and_then(|s| {
            s.parse::<u64>().ok().or_else(|| {
                chrono::DateTime::parse_from_rfc2822(s)
                    .ok()
                    .map(|d| (d.timestamp().max(0) as u64).saturating_sub(at))
            })
        })
        .unwrap_or(0)
}
pub fn updated(old: Cached, result: std::result::Result<Usage, Failure>, at: u64) -> Cached {
    updated_with_interval(old, result, at, store::DEFAULT_POLL_INTERVAL_SECONDS)
}

fn updated_with_interval(
    old: Cached,
    result: std::result::Result<Usage, Failure>,
    at: u64,
    interval: u64,
) -> Cached {
    match result {
        Ok(usage) => {
            let mut entry = Cached {
                usage,
                fetched_at: at,
                fresh_until: Some(at.saturating_add(interval.max(STALE_AFTER))),
                next_poll_at: at.saturating_add(interval),
                last_attempt: at,
                ..Cached::default()
            };
            entry.preserve_limits(&old);
            entry
        }
        Err(e) => {
            let failures = old.failures.saturating_add(1);
            let backoff = 60u64
                .saturating_mul(1u64 << failures.saturating_sub(1).min(4))
                .min(900)
                .max(if e.kind == "http-429" { interval } else { 0 })
                .max(e.retry_after);
            // A usage 429 says nothing about the login: a profile's own auth
            // failure stays (until its login changes), with the 429's wait.
            let sticky = e.kind == "http-429" && auth_failure(&old);
            let until = at.saturating_add(backoff);
            Cached {
                usage_retry_until: if e.kind == "http-429" {
                    until
                } else {
                    old.usage_retry_until
                },
                login_changed: false,
                next_poll_at: until,
                failures,
                error: if sticky {
                    old.error.clone()
                } else {
                    Some(e.kind.to_owned())
                },
                last_attempt: at,
                http_status: if sticky { old.http_status } else { e.status },
                retry_after: (e.retry_after > 0).then_some(e.retry_after),
                ..old
            }
        }
    }
}
pub fn cached_with<F>(store: &Store, account: &Account, at: u64, fetcher: F) -> Result<Cached>
where
    F: FnOnce(&Path) -> std::result::Result<Usage, Failure>,
{
    cached_mode_with(store, account, at, false, fetcher)
}

fn read_cache(path: &Path, ignore_invalid_json: bool) -> Result<Cached> {
    if !path.exists() {
        return Ok(Cached::default());
    }
    if ignore_invalid_json {
        // A force poll can replace invalid quota data while retaining the
        // private-file checks and the atomic write after a fetch attempt.
        return match store::read_private(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
            Err(Error(store::PRIVATE_FILE_TOO_LARGE)) => Ok(Cached::default()),
            Err(err) => Err(err),
        };
    }
    store::json_read(path)
}

/// How long an explicit (forced) read waits for another process's fetch of
/// the same account before returning the cache as it is.
const FORCED_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
/// At most one Claude usage request per login (all its profiles, forced
/// reads included) in this long.
pub const CLAUDE_USAGE_FLOOR: u64 = 300;
/// How recent an alias's poll must be for a forced read of the same login
/// to use its outcome instead of polling again: one `usage --refresh` pass
/// over every row asks each login once.
pub const ALIAS_FORCED_WINDOW: u64 = 30;

pub fn cached_mode_with<F>(
    store: &Store,
    account: &Account,
    at: u64,
    force: bool,
    fetcher: F,
) -> Result<Cached>
where
    F: FnOnce(&Path) -> std::result::Result<Usage, Failure>,
{
    // The decision and the cache writes happen under the store lock; the
    // fetch itself does not. Every supervisor takes the store lock on its
    // terminal thread, so a network call under it would stall typing in
    // every session. A usage lock per login keeps it one fetch at a time.
    let (old, path, profile) = match fresh_enough(store, account, at, force)? {
        Decision::Cached(cached) => return Ok(cached),
        Decision::Fetch { old, path, profile } => (old, path, profile),
    };
    let wait = if force {
        FORCED_WAIT
    } else {
        std::time::Duration::ZERO
    };
    let waiting = std::time::Instant::now();
    let Some(_fetching) = store.usage_lock(account, wait)? else {
        // Another process is fetching this login: use what it leaves.
        let _lock = store.lock()?;
        return read_cache(&path, force).or(Ok(old));
    };
    // Time moved on while waiting for another fetch.
    let at = at.saturating_add(waiting.elapsed().as_secs());
    // It may have just finished: decide again before fetching.
    let (snapshot, path) = match fresh_enough(store, account, at, force)? {
        Decision::Cached(cached) => return Ok(cached),
        Decision::Fetch { path, .. } => (read_cache(&path, force)?, path),
    };
    let digest = credential_digest(store, account);
    let result = fetcher(&profile);
    let auth_failed = result.as_ref().err().is_some_and(failure_is_auth);
    let _lock = store.lock()?;
    // The account may have been removed or renamed during the fetch; writing
    // would recreate its old profile directory and block that label.
    let state = store.load()?;
    if store
        .account(&state, account.provider, Some(&account.label))
        .is_err()
    {
        return Ok(updated_with_interval(
            snapshot,
            result,
            at,
            store.poll_interval_seconds(),
        ));
    }
    let latest = read_cache(&path, force)?;
    // Newest observation wins: a reading stored while this fetch ran (a
    // confirming read, which takes no usage lock) is newer than this one.
    if latest.fetched_at > snapshot.fetched_at {
        return Ok(latest);
    }
    let mut entry = merged(&snapshot, latest, result, at, store.poll_interval_seconds());
    if auth_failed {
        entry.auth_digest = digest;
    }
    store::json_write(&path, &entry)?;
    Ok(entry)
}
/// The cache after a fetch that started from `snapshot`, when `latest` is
/// what is stored now. Writes made during the fetch win where they carry
/// news the fetch can't have seen: a limit the provider reported
/// (mark_limited), and a rotated login that clears an auth backoff
/// (credentials_changed).
pub(crate) fn merged(
    snapshot: &Cached,
    latest: Cached,
    result: std::result::Result<Usage, Failure>,
    at: u64,
    interval: u64,
) -> Cached {
    let changed = serde_json::to_value(snapshot).ok() != serde_json::to_value(&latest).ok();
    let marked = (changed && latest.error.as_deref() == Some("provider-limit")).then(|| {
        (
            latest.error.clone(),
            latest.http_status,
            latest.retry_after,
            latest.next_poll_at,
        )
    });
    let retry_now = changed && latest.next_poll_at < snapshot.next_poll_at;
    let failed = result.is_err();
    let mut entry = updated_with_interval(latest, result, at, interval);
    if let Some((error, http_status, retry_after, next_poll_at)) = marked {
        entry.error = error;
        entry.http_status = http_status;
        entry.retry_after = retry_after;
        entry.next_poll_at = entry.next_poll_at.max(next_poll_at);
    } else if failed && retry_now {
        // The failure may have used the login that was just replaced.
        entry.next_poll_at = at;
    }
    entry
}
enum Decision {
    Cached(Cached),
    Fetch {
        old: Cached,
        path: PathBuf,
        profile: PathBuf,
    },
}
/// The usage endpoint itself answered 429 (not the token endpoint, and not
/// a provider limit seen in a session).
pub(crate) fn usage_rate_limited(c: &Cached) -> bool {
    c.error.as_deref() == Some("http-429") && c.http_status == Some(429)
}
/// The usage endpoint's 429 still asks this row to wait, whatever error it
/// shows now.
fn usage_wait(c: &Cached, at: u64) -> bool {
    at < c.usage_retry_until || (usage_rate_limited(c) && at < c.next_poll_at)
}
/// For a row whose usage check is rate-limited (the usage endpoint's 429):
/// its last known use, if that reading is from the weekly window still
/// running (none of its windows has reset since, bar the session window,
/// which only lowers it). None for any other row.
pub fn rate_limited_last_known(c: &Cached, at: u64) -> Option<f64> {
    if !usage_rate_limited(c)
        || c.error.as_deref() == Some("provider-limit")
        || c.error.as_deref() == Some("http-401")
        || c.http_status == Some(401)
        || c.fetched_at == 0
        || !c.unverified_limits.is_empty()
        || c.usage.ordinary_usage == OrdinaryUsage::Denied
    {
        return None;
    }
    c.usage.weekly(at)?;
    c.usage
        .windows
        .iter()
        .filter(|w| w.resets_at.is_none_or(|r| r > at))
        .map(|w| w.used_percent)
        .reduce(f64::max)
}
/// What this profile's own login file says about its access token, from
/// metadata only (its expiry, whether a refresh token is present).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Login {
    /// Not expired, or nothing known locally (not Claude, no file).
    Valid,
    /// Expired, with a refresh token to renew it from.
    Renewable,
    /// Expired with nothing to renew it from.
    Expired,
}
pub fn local_login(store: &Store, account: &Account, at: u64) -> Login {
    if account.provider != Provider::Claude {
        return Login::Valid;
    }
    let Some(auth) = store
        .profile(account.provider, &account.label)
        .ok()
        .and_then(|p| store::json_read::<Value>(&p.join(account.provider.auth_file())).ok())
    else {
        return Login::Valid;
    };
    local_login_from_value(account.provider, &auth, at)
}
pub(crate) fn local_login_from_value(provider: Provider, auth: &Value, at: u64) -> Login {
    if provider != Provider::Claude {
        return Login::Valid;
    }
    if crate::refresh::expires_at(provider, auth).is_none_or(|expiry| expiry > at) {
        return Login::Valid;
    }
    let refreshable = auth
        .pointer("/claudeAiOauth/refreshToken")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.is_empty());
    if refreshable {
        Login::Renewable
    } else {
        Login::Expired
    }
}
/// The row as selection (and, with `display`, status) should judge it: a
/// locally expired login wins over any usage error but an auth one, which
/// already says the login is the trouble. Selection skips an expired login
/// with nothing to renew it from; status also says when a renewable one
/// is stale rather than showing the usage error it hides. Never stored.
pub fn judged(mut c: Cached, login: Login, display: bool) -> Cached {
    let class = match login {
        Login::Valid => return c,
        Login::Expired => "claude-login-expired",
        Login::Renewable if display && c.error.is_some() => "claude-access-stale",
        Login::Renewable => return c,
    };
    if !c.is_auth_expired() && (login == Login::Expired || !auth_failure(&c)) {
        c.error = Some(class.into());
        c.http_status = None;
        c.retry_after = None;
    }
    c
}
/// A renewal attempted outside a usage fetch failed: the row says so (an
/// auth-class failure) and keeps its usage backoff.
fn record_refresh_failure(store: &Store, account: &Account, failure: &Failure) -> Result<()> {
    let _lock = store.lock()?;
    let state = store.load()?;
    if store
        .account(&state, account.provider, Some(&account.label))
        .is_err()
    {
        return Ok(());
    }
    let path = store
        .profile(account.provider, &account.label)?
        .join("usage-cache.json");
    let mut c = read_cache(&path, true)?;
    c.error = Some(failure.kind.to_owned());
    c.http_status = failure.status;
    c.auth_digest = credential_digest(store, account);
    store::json_write(&path, &c)
}
/// A short hash of this profile's login (its access and refresh tokens),
/// to tell whether it changed; never the login itself.
pub(crate) fn credential_digest(store: &Store, account: &Account) -> Option<String> {
    let auth: Value = store::json_read(
        &store
            .profile(account.provider, &account.label)
            .ok()?
            .join(account.provider.auth_file()),
    )
    .ok()?;
    credential_digest_from_value(account.provider, &auth)
}
pub(crate) fn credential_digest_from_value(provider: Provider, auth: &Value) -> Option<String> {
    let (access, refresh) = match provider {
        Provider::Claude => ("/claudeAiOauth/accessToken", "/claudeAiOauth/refreshToken"),
        Provider::Codex => ("/tokens/access_token", "/tokens/refresh_token"),
        Provider::Agy => ("/token/access_token", "/token/refresh_token"),
    };
    let token = |p: &str| auth.pointer(p).and_then(Value::as_str).unwrap_or_default();
    let bytes = serde_json::to_vec(&(token(access), token(refresh))).ok()?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
    Some(
        digest.as_ref()[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}
fn failure_is_auth(f: &Failure) -> bool {
    matches!(f.status, Some(401 | 403))
        || matches!(f.kind, "http-401" | "http-403")
        || f.kind.starts_with("refresh-")
        || f.kind.ends_with("invalid-grant")
}
/// An auth failure answered for a login that has since changed no longer
/// applies: clear it (a usage Retry-After still running stays a 429).
/// True if it changed `c`.
fn clear_if_login_changed(store: &Store, account: &Account, c: &mut Cached, at: u64) -> bool {
    // Compared only when both are known: an unreadable login is no change.
    let Some(now_digest) = credential_digest(store, account) else {
        return false;
    };
    if !auth_failure(c) || c.auth_digest.as_ref().is_none_or(|d| *d == now_digest) {
        return false;
    }
    c.auth_digest = None;
    c.failures = 0;
    c.login_changed = true;
    if usage_wait(c, at) {
        c.error = Some("http-429".into());
        c.http_status = Some(429);
    } else {
        c.error = None;
        c.http_status = None;
        c.retry_after = None;
        c.next_poll_at = 0;
    }
    true
}
/// A failure only this profile's own sign-in can fix.
fn auth_failure(c: &Cached) -> bool {
    matches!(c.http_status, Some(401 | 403))
        || c.error.as_deref().is_some_and(|e| {
            matches!(e, "http-401" | "http-403")
                || e.starts_with("refresh-")
                || e.ends_with("invalid-grant")
        })
}
/// Under the store lock: the cache if it is still good (or a fresh alias's
/// reading, which it adopts), else what a fetch needs.
fn fresh_enough(store: &Store, account: &Account, at: u64, force: bool) -> Result<Decision> {
    let _lock = store.lock()?;
    let state = store.load()?;
    store.account(&state, account.provider, Some(&account.label))?;
    let profile = store.profile(account.provider, &account.label)?;
    let path = profile.join("usage-cache.json");
    let mut old = read_cache(&path, force)?;
    if clear_if_login_changed(store, account, &mut old, at) {
        store::json_write(&path, &old)?;
    }
    if account.provider == Provider::Agy && old.error.as_deref() == Some("provider-limit") {
        // Older builds could mark Agy from screen text alone. Read native
        // quota now instead of waiting for that mark's backoff to lapse.
        old.next_poll_at = 0;
    }
    if old.error.is_some() && old.retry_after.is_none() {
        old.next_poll_at = old.next_poll_at.min(
            old.last_attempt
                .max(old.fetched_at)
                .saturating_add(900.max(store.poll_interval_seconds())),
        );
    }
    let reset_due = old
        .reset_times()
        .any(|r| r <= at && old.last_attempt.max(old.fetched_at) < r);
    let shared = account.provider == Provider::Claude && !auth_failure(&old);
    let mut siblings = Vec::new();
    for alias in crate::identity::duplicates(store, account, &state.accounts) {
        let sibling = store
            .profile(account.provider, &alias)?
            .join("usage-cache.json");
        if sibling.exists() {
            siblings.push(store::json_read::<Cached>(&sibling)?);
        }
    }
    // Claude's usage endpoint rate-limits a login hard (Retry-After of most
    // of an hour): whichever profile asks, forced or not, a login is asked
    // at most once per CLAUDE_USAGE_FLOOR, and never during its 429's
    // Retry-After, not even for a passed reset. Meanwhile a read is served
    // from cache (or a sibling's newer reading).
    // An auth failure earns no usage 429, and a changed login should be
    // read: neither waits for the floor (a running Retry-After still holds).
    let floor_free = auth_failure(&old) || old.login_changed;
    let held = account.provider == Provider::Claude && {
        let polled = |c: &Cached| c.last_attempt.max(c.fetched_at);
        let last = siblings.iter().map(polled).fold(polled(&old), u64::max);
        (!floor_free && last > 0 && at < last.saturating_add(CLAUDE_USAGE_FLOOR))
            || std::iter::once(&old)
                .chain(&siblings)
                .any(|c| usage_wait(c, at))
    };
    // A Claude alias waiting (its own 429, or the floor) still takes a
    // sibling's newer reading (no request): the login may be spent since.
    let own_wait = !force && !reset_due && at < old.next_poll_at;
    let waiting = own_wait || held;
    if waiting && !(shared && (held || usage_rate_limited(&old))) {
        return Ok(Decision::Cached(old));
    }
    // Aliases of one login share one quota: an unforced read reuses a
    // sibling's fresh reading instead of fetching again. Claude aliases
    // (one account in one organization) also share the usage endpoint's
    // rate limit, and a forced read reuses a sibling's poll from the last
    // ALIAS_FORCED_WINDOW seconds (or the floor), so one pass over every
    // row asks each login once. Codex identity is the workspace, which
    // members share, so it gets neither. An alias's own auth failure is
    // never replaced.
    if force && !shared {
        return Ok(Decision::Fetch { old, path, profile });
    }
    let recent = |polled: u64| !force || held || at < polled.saturating_add(ALIAS_FORCED_WINDOW);
    for mut other in siblings {
        if other.error.is_none()
            && other.fetched_at > old.fetched_at
            && recent(other.fetched_at)
            && at
                < other
                    .fetched_at
                    .saturating_add(store.poll_interval_seconds())
            && other.used(at).is_some()
        {
            other.preserve_limits(&old);
            if other.used(at).is_none() {
                continue;
            }
            store::json_write(&path, &other)?;
            return Ok(Decision::Cached(other));
        }
        // The provider rate-limits the login, not the profile: every alias
        // waits out the usage endpoint's 429 and its Retry-After.
        if shared
            && !own_wait
            && usage_rate_limited(&other)
            && other.last_attempt > old.last_attempt
            && recent(other.last_attempt)
            && at < other.next_poll_at
        {
            let entry = Cached {
                error: other.error,
                http_status: other.http_status,
                retry_after: other.retry_after,
                next_poll_at: other.next_poll_at,
                last_attempt: other.last_attempt,
                usage_retry_until: other.usage_retry_until.max(old.usage_retry_until),
                ..old
            };
            store::json_write(&path, &entry)?;
            return Ok(Decision::Cached(entry));
        }
    }
    if waiting {
        return Ok(Decision::Cached(old));
    }
    Ok(Decision::Fetch { old, path, profile })
}
/// A quota observation fetched by this call, now: the provider's own answer,
/// never a cached one. A follower asks the owner for synced providers.
/// Agy stays local to the account store.
pub fn fresh_read(store: &Store, account: &Account) -> Option<Usage> {
    if account.provider != Provider::Agy && crate::coordination::follower(store).ok()? {
        return crate::coordination::poll_fresh(store, account)
            .ok()
            .flatten();
    }
    // refresh takes the store lock itself, never across the request.
    let refresh = |force: bool| crate::refresh::refresh(store, account, now(), force);
    fresh_read_with(store, account, now(), |p| {
        fetch_refreshing(account, p, refresh, |p| {
            fetch_with_agy_program(account, p, store.agy_program())
        })
    })
}
/// `fresh_read` with the fetch given (tests).
pub fn fresh_read_with<F>(store: &Store, account: &Account, at: u64, fetcher: F) -> Option<Usage>
where
    F: FnOnce(&Path) -> std::result::Result<Usage, Failure>,
{
    // No per-login usage lock: an abandoned read (its RPC hung) must never
    // block the next one. The answer is merged into the cache afterwards,
    // under the store lock, as any fetch is.
    let profile = store.profile(account.provider, &account.label).ok()?;
    let path = profile.join("usage-cache.json");
    let snapshot = {
        let _lock = store.lock().ok()?;
        let snapshot = read_cache(&path, true).ok()?;
        // A Claude login under a usage 429 (any of its profiles) would only
        // earn another: no answer until its Retry-After has passed.
        if account.provider == Provider::Claude {
            let state = store.load().ok()?;
            let limited = |c: &Cached| usage_wait(c, at);
            let sibling_limited = crate::identity::duplicates(store, account, &state.accounts)
                .iter()
                .filter_map(|alias| store.profile(account.provider, alias).ok())
                .map(|p| p.join("usage-cache.json"))
                .filter(|p| p.exists())
                .any(|p| store::json_read::<Cached>(&p).is_ok_and(|c| limited(&c)));
            if limited(&snapshot) || sibling_limited {
                return None;
            }
        }
        snapshot
    };
    let result = fetcher(&profile);
    let fresh = result.as_ref().ok().cloned();
    // The answer is the provider's, returned as it came; storing it is
    // required too (a failed commit means no confirming answer).
    let _lock = store.lock().ok()?;
    let state = store.load().ok()?;
    store
        .account(&state, account.provider, Some(&account.label))
        .ok()?;
    let latest = read_cache(&path, true).ok()?;
    // Newest observation wins: another reading stored while this one ran
    // is newer, and this one must not replace it, nor confirm anything.
    if latest.fetched_at > snapshot.fetched_at || latest.last_attempt > snapshot.last_attempt {
        return None;
    }
    store::json_write(
        &path,
        &merged(&snapshot, latest, result, at, store.poll_interval_seconds()),
    )
    .ok()?;
    fresh
}
/// `cached_mode_with`, renewing a locally expired Claude login with
/// `refresh` even while the usage check waits out a backoff (tests give
/// both the refresh and the fetch).
pub fn cached_mode_refreshing<F>(
    store: &Store,
    account: &Account,
    at: u64,
    force: bool,
    refresh: impl Fn(bool) -> std::result::Result<bool, Failure>,
    fetcher: F,
) -> Result<Cached>
where
    F: FnOnce(&Path) -> std::result::Result<Usage, Failure>,
{
    // A fetch renews a due login itself (fetch_refreshing); a backoff
    // skips the fetch, and with it the only renewal of an idle login, for
    // as long as a Retry-After lasts. Renew it anyway: the token endpoint
    // is not the usage endpoint, and refresh keeps its own backoff.
    if local_login(store, account, at) == Login::Renewable {
        let waiting = {
            let _lock = store.lock()?;
            let path = store
                .profile(account.provider, &account.label)?
                .join("usage-cache.json");
            !force && at < read_cache(&path, true)?.next_poll_at
        };
        if waiting && let Err(failure) = refresh(false) {
            record_refresh_failure(store, account, &failure)?;
        }
    }
    let cached = cached_mode_with(store, account, at, force, fetcher)?;
    Ok(judged(cached, local_login(store, account, at), false))
}
pub fn cached(store: &Store, account: &Account) -> Result<Cached> {
    cached_force(store, account, false)
}
/// The read a usage-reset step makes: the cached reading while it's due
/// for no poll, as an ordinary read, except that it is due now when
/// - it was taken before `since` (when a reset was redeemed, or a redeem
///   request sent), or in that same second, without a failure since; or
/// - it carries aswap's own limit mark (`provider-limit`), which only
///   spaces out ordinary polls of an account a session just found limited.
///
/// A failure's backoff and a provider's Retry-After always hold, so this
/// fetches at most once per redemption or limit mark.
pub fn cached_for_reset(store: &Store, account: &Account, since: Option<u64>) -> Result<Cached> {
    let cached = cached(store, account)?;
    if reset_read_due(&cached, since, now()) {
        return cached_force(store, account, true);
    }
    Ok(cached)
}
/// Whether [`cached_for_reset`] reads `cached` again now.
fn reset_read_due(cached: &Cached, since: Option<u64>, at: u64) -> bool {
    // A usage 429's Retry-After, as a time (`retry_after` is its seconds).
    if cached.usage_retry_until > at {
        return false;
    }
    let before = since.is_some_and(|since| {
        cached.error.is_none() && cached.last_attempt.max(cached.fetched_at) <= since
    });
    before || cached.error.as_deref() == Some("provider-limit")
}
#[cfg(test)]
mod reset_read_tests {
    use super::*;

    #[test]
    fn a_reset_read_fetches_only_a_reading_it_knows_is_out_of_date() {
        const AT: u64 = 1_800_000_000;
        let fresh = Cached {
            fetched_at: AT - 10,
            last_attempt: AT - 10,
            next_poll_at: AT + 170,
            ..Default::default()
        };
        // An ordinary reading is used as it is: no forced read.
        assert!(!reset_read_due(&fresh, None, AT));
        // Taken before (or in the second of) a redemption: due.
        assert!(reset_read_due(&fresh, Some(AT - 10), AT));
        assert!(reset_read_due(&fresh, Some(AT - 5), AT));
        assert!(!reset_read_due(&fresh, Some(AT - 11), AT));
        // aswap's own limit mark: due.
        let marked = Cached {
            error: Some("provider-limit".into()),
            ..fresh.clone()
        };
        assert!(reset_read_due(&marked, None, AT));
        // A failure's backoff holds, before a redemption or not.
        let failed = Cached {
            error: Some("codex-rpc-unavailable".into()),
            ..fresh.clone()
        };
        assert!(!reset_read_due(&failed, None, AT));
        assert!(!reset_read_due(&failed, Some(AT), AT));
        // And a provider's Retry-After holds over everything: a usage 429
        // as `updated` records it (Retry-After in seconds, held until
        // `usage_retry_until`, at least the default poll interval), then
        // aswap's own limit mark on top.
        let mut failure = Failure::new("http-429");
        failure.status = Some(429);
        failure.retry_after = 600;
        let throttled = updated(fresh.clone(), Err(failure), AT - 5);
        let default_wait = store::DEFAULT_POLL_INTERVAL_SECONDS;
        for c in [
            throttled.clone(),
            Cached {
                error: Some("provider-limit".into()),
                ..throttled.clone()
            },
        ] {
            assert!(!reset_read_due(&c, Some(AT), AT), "{c:?}");
            assert!(!reset_read_due(&c, None, AT + 590), "{c:?}");
            assert!(!reset_read_due(&c, None, AT + default_wait - 10), "{c:?}");
        }
        // Once the configured interval has passed, aswap's mark is read again.
        let marked_after = Cached {
            error: Some("provider-limit".into()),
            ..throttled
        };
        assert!(reset_read_due(&marked_after, None, AT + default_wait));
        // A Retry-After longer than the default interval also holds until it passes.
        failure.retry_after = default_wait + 300;
        let longer = updated(fresh, Err(failure), AT - 5);
        let marked_longer = Cached {
            error: Some("provider-limit".into()),
            ..longer
        };
        assert!(!reset_read_due(&marked_longer, None, AT + default_wait));
        assert!(reset_read_due(
            &marked_longer,
            None,
            AT + default_wait + 300
        ));
    }
}
pub fn cached_force(store: &Store, account: &Account, force: bool) -> Result<Cached> {
    cached_renewing(store, account, force, true)
}
/// `cached`, but a stale agy login is left as it is (no renewal): a
/// recovery pass renews at most one account itself
/// (`runner::renewal_candidate`).
pub fn cached_passive(store: &Store, account: &Account) -> Result<Cached> {
    cached_renewing(store, account, false, false)
}
fn cached_renewing(store: &Store, account: &Account, force: bool, renew: bool) -> Result<Cached> {
    // agy accounts are local everywhere (never synced), so a follower reads
    // them like an owner does.
    if account.provider != Provider::Agy && crate::coordination::follower(store)? {
        let result = crate::coordination::poll(store, force.then_some(account), false);
        let _lock = store.lock()?;
        let path = store
            .profile(account.provider, &account.label)?
            .join("usage-cache.json");
        let mut cached = read_cache(&path, force)?;
        if result.is_err() && !cached.is_auth_expired() {
            cached.error = Some("sync-unavailable".into());
            cached.http_status = None;
        }
        return Ok(judged(cached, local_login(store, account, now()), false));
    }

    // A refresh rewrites shared state (views, aliases): it takes the store
    // lock itself for that, never across the token request.
    let refresh = |force: bool| {
        if !renew && account.provider == Provider::Agy {
            return Ok(false);
        }
        crate::refresh::refresh(store, account, now(), force)
    };
    cached_mode_refreshing(store, account, now(), force, refresh, |p| {
        fetch_refreshing(account, p, refresh, |p| {
            fetch_with_agy_program(account, p, store.agy_program())
        })
    })
}
/// One usage fetch, refreshing the login first when it is due and forcing
/// one retry after a refresh only when `refresh_warranted` says the failure
/// was about auth.
fn fetch_refreshing(
    account: &Account,
    profile: &Path,
    refresh: impl Fn(bool) -> std::result::Result<bool, Failure>,
    fetch: impl Fn(&Path) -> std::result::Result<Usage, Failure>,
) -> std::result::Result<Usage, Failure> {
    refresh(false)?;
    let first = fetch(profile);
    if first
        .as_ref()
        .err()
        .is_some_and(|e| refresh_warranted(account.provider, profile, e, now()))
        && refresh(true)?
    {
        fetch(profile)
    } else {
        first
    }
}
/// Whether a failed fetch justifies forcing a token refresh. A forced
/// refresh skips the backoff gate and rotates the login, which revokes the
/// access token of every running view of it, so only an auth failure counts:
/// an explicit 401, or a Codex app-server that failed while the stored access
/// token had expired. A changed response shape, an app-server that exits
/// early, or any other transport failure never rotates.
pub(crate) fn refresh_warranted(
    provider: Provider,
    profile: &Path,
    failure: &Failure,
    at: u64,
) -> bool {
    if failure.status == Some(401) {
        return true;
    }
    provider == Provider::Codex
        && failure.kind == "codex-rpc-unavailable"
        && store::json_read::<Value>(&profile.join(provider.auth_file()))
            .ok()
            .and_then(|auth| crate::refresh::expires_at(provider, &auth))
            .is_some_and(|expiry| expiry <= at)
}
/// Ranks two eligible accounts: soonest weekly reset first under
/// `WeeklyReset` (unknown resets last), then most headroom.
fn rank(prefer: Prefer, a: &Cached, b: &Cached, at: u64) -> std::cmp::Ordering {
    let by_reset = match prefer {
        Prefer::Headroom => std::cmp::Ordering::Equal,
        Prefer::WeeklyReset => match (a.usage.weekly_reset(at), b.usage.weekly_reset(at)) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        },
    };
    by_reset.then_with(|| a.used(at).unwrap().total_cmp(&b.used(at).unwrap()))
}
/// Prefer fresh quotas below the threshold with hysteresis and cooldown.
/// An exhausted account may use remaining quota above the soft threshold.
pub fn choose<'a>(
    current: &str,
    entries: &'a [(Account, Cached)],
    settings: &store::Auto,
    at: u64,
    limited: bool,
    pinned: Option<&str>,
) -> Option<&'a Account> {
    let threshold = settings.threshold;
    let (_, current_cache) = entries.iter().find(|(a, _)| a.label == current)?;
    let used = current_cache.used(at);
    let current_health = current_cache.health(at);
    let exhausted =
        limited || !settings.allows(current, pinned) || current_cache.is_exhausted_or_unusable(at);
    let stale_unpinned = current_health == AccountHealth::Stale
        && pinned != Some(current)
        && current_cache.fetched_at > 0;
    if !exhausted
        && !stale_unpinned
        && (pinned == Some(current)
            || used.is_none_or(|v| v < threshold || at.saturating_sub(settings.last_switch) < 300))
    {
        return None;
    }
    let eligible = |ceiling: f64, forced: bool, preference: Prefer| {
        entries
            .iter()
            .filter(|(a, c)| {
                a.label != current
                    && settings.allows(&a.label, pinned)
                    && c.used(at).is_some_and(|v| {
                        v < ceiling && (forced || used.is_some_and(|u| u - v >= 10.0))
                    })
            })
            .min_by(|(_, a), (_, b)| rank(preference, a, b, at))
            .map(|(a, _)| a)
    };
    // Every known account is at or over the threshold: one whose usage
    // check is only rate-limited, last known under it in this weekly
    // window, is the better bet (lowest first). If it is spent after all,
    // its session's limit notice takes the usual path.
    let rate_limited = || {
        entries
            .iter()
            .filter(|(a, _)| a.label != current && settings.allows(&a.label, pinned))
            .filter_map(|(a, c)| {
                rate_limited_last_known(c, at)
                    .filter(|v| *v < threshold)
                    .map(|v| (a, v))
            })
            .min_by(|(_, x), (_, y)| x.total_cmp(y))
            .map(|(a, _)| a)
    };
    eligible(threshold, exhausted || stale_unpinned, settings.prefer)
        .or_else(|| exhausted.then(rate_limited).flatten())
        .or_else(|| {
            exhausted
                .then(|| eligible(100.0, true, Prefer::Headroom))
                .flatten()
        })
}
/// A switch that is not forced by quota: with `WeeklyReset`, a new launch (or
/// the selection monitor) moves to an eligible account whose weekly window
/// resets strictly sooner than the current one's. Running sessions are never
/// interrupted for this; only `choose` stops a child.
pub fn prefer_at_launch<'a>(
    current: &str,
    entries: &'a [(Account, Cached)],
    settings: &store::Auto,
    at: u64,
) -> Option<&'a Account> {
    let prefer = settings.prefer;
    if prefer != Prefer::WeeklyReset {
        return None;
    }
    let (_, mine) = entries.iter().find(|(a, _)| a.label == current)?;
    let best = entries
        .iter()
        .filter(|(a, c)| {
            settings.allows(&a.label, None) && c.used(at).is_some_and(|v| v < settings.threshold)
        })
        .min_by(|(_, a), (_, b)| rank(prefer, a, b, at))?;
    let sooner = match (best.1.usage.weekly_reset(at), mine.usage.weekly_reset(at)) {
        (Some(x), Some(y)) => x < y,
        (Some(_), None) => true,
        _ => false,
    };
    (best.0.label != current && sooner).then_some(&best.0)
}

/// Lock-free corroboration for a screen-only Claude auth notice when a
/// transcript is known or being resumed: reads a single snapshot of the
/// profile's credentials and returns true only when that snapshot matches the
/// child's `launched_access` fingerprint AND either the access token is locally
/// expired with no refresh token, or the persisted usage cache carries a
/// matching `auth_digest` with an access-token expiry (`http-401` /
/// `claude-login-expired`).
pub fn cached_access_auth_expired(
    store: &Store,
    account: &Account,
    launched_access: Option<&[u8]>,
    at: u64,
) -> bool {
    let Some(expected) = launched_access else {
        return false;
    };
    let Ok(profile) = store.profile(account.provider, &account.label) else {
        return false;
    };
    let Ok(auth) = store::json_read::<Value>(&profile.join(account.provider.auth_file())) else {
        return false;
    };
    if access_token_digest_from_value(account.provider, &auth).as_deref() != Some(expected) {
        return false;
    }
    if local_login_from_value(account.provider, &auth, at) == Login::Expired {
        return true;
    }
    let Ok(cache) = store::json_read::<Cached>(&profile.join("usage-cache.json")) else {
        return false;
    };
    if !matches!(
        cache.error.as_deref(),
        Some("http-401" | "claude-login-expired")
    ) {
        return false;
    }
    matches!(
        (&cache.auth_digest, credential_digest_from_value(account.provider, &auth)),
        (Some(recorded), Some(current)) if recorded == &current
    )
}

/// SHA-256 digest of an auth file's access token (used to compare a launched
/// view's token against the canonical profile under the store lock).
pub fn access_token_digest(provider: Provider, path: &Path) -> Option<Vec<u8>> {
    let auth: Value = store::json_read(path).ok()?;
    access_token_digest_from_value(provider, &auth)
}
pub(crate) fn access_token_digest_from_value(provider: Provider, auth: &Value) -> Option<Vec<u8>> {
    let pointer = match provider {
        Provider::Claude => "/claudeAiOauth/accessToken",
        Provider::Codex => "/tokens/access_token",
        Provider::Agy => "/token/access_token",
    };
    let token = auth.pointer(pointer)?.as_str()?;
    Some(
        ring::digest::digest(&ring::digest::SHA256, token.as_bytes())
            .as_ref()
            .to_vec(),
    )
}

/// A provider rejected this session's credentials; preserve quota as last-known.
pub fn mark_auth_expired(store: &Store, account: &Account) -> Result<()> {
    mark_auth_expired_for(store, account, None)
}

/// Like [`mark_auth_expired`], but when `expected_access` (the access-token
/// digest from the launched view) is provided, skips stamping `http-401` if the
/// canonical profile's access token already rotated under the store lock.
pub fn mark_auth_expired_for(
    store: &Store,
    account: &Account,
    expected_access: Option<&[u8]>,
) -> Result<()> {
    let _lock = store.lock()?;
    let profile = store.profile(account.provider, &account.label)?;
    if let Some(expected) = expected_access {
        let current_access = access_token_digest(
            account.provider,
            &profile.join(account.provider.auth_file()),
        );
        if current_access.as_deref() != Some(expected) {
            return Ok(());
        }
    }
    let path = profile.join("usage-cache.json");
    let mut entry: Cached = if path.exists() {
        store::json_read(&path)?
    } else {
        Cached::default()
    };
    entry.error = Some("http-401".into());
    entry.http_status = Some(401);
    entry.auth_digest = credential_digest(store, account);
    entry.last_attempt = now();
    entry.next_poll_at = now().saturating_add(TTL);
    store::json_write(&path, &entry)
}

pub fn mark_limited(store: &Store, account: &Account) -> Result<()> {
    let _lock = store.lock()?;
    let path = store
        .profile(account.provider, &account.label)?
        .join("usage-cache.json");
    let mut entry: Cached = if path.exists() {
        store::json_read(&path)?
    } else {
        Cached::default()
    };
    entry.error = Some("provider-limit".into());
    if entry.http_status != Some(429) {
        entry.http_status = None;
        entry.retry_after = None;
    }
    entry.last_attempt = now();
    entry.next_poll_at = entry.next_poll_at.max(now().saturating_add(TTL));
    store::json_write(&path, &entry)
}

/// Mark only one `agy` quota family (`gemini-*` or `3p-*`) as exhausted in the
/// shared cache without poisoning the other family's buckets with a global
/// `provider-limit` error.
pub fn mark_agy_family_limited(
    store: &Store,
    account: &Account,
    family: crate::agy::Family,
) -> Result<()> {
    let _lock = store.lock()?;
    let path = store
        .profile(account.provider, &account.label)?
        .join("usage-cache.json");
    let mut entry: Cached = if path.exists() {
        store::json_read(&path)?
    } else {
        Cached::default()
    };
    let mut touched = false;
    for window in &mut entry.usage.windows {
        if crate::agy::bucket_family(&window.name) == Some(family) {
            window.used_percent = 100.0;
            touched = true;
        }
    }
    if !touched {
        let name = match family {
            crate::agy::Family::Gemini => "gemini-weekly",
            crate::agy::Family::ThirdParty => "3p-weekly",
        };
        entry.usage.windows.push(Window {
            name: name.into(),
            used_percent: 100.0,
            resets_at: None,
            duration_minutes: Some(10080),
            codex_slot: None,
        });
    }
    entry.last_attempt = now();
    store::json_write(&path, &entry)
}

/// After `aswap reauth`: the account's usage errors and backoff are gone,
/// so its next read uses the new login; a provider's Retry-After still
/// holds. A login of another account drops the old account's reading too.
pub(crate) fn login_replaced(store: &Store, account: &Account, same: bool) -> Result<()> {
    let path = store
        .profile(account.provider, &account.label)?
        .join("usage-cache.json");
    if !path.exists() {
        return Ok(());
    }
    if !same {
        return std::fs::remove_file(&path).safe("cannot clear the usage reading");
    }
    let mut cache = read_cache(&path, true)?;
    cache.error = None;
    cache.http_status = None;
    cache.failures = 0;
    // A usage 429's Retry-After still holds (`usage_retry_until` is when
    // it ends; `retry_after` is only its length).
    cache.next_poll_at = cache.usage_retry_until.max(now());
    store::json_write(&path, &cache)
}
/// Caller holds the store lock. A newly rotated access token invalidates only
/// authentication backoff; a provider's Retry-After remains authoritative.
pub fn credentials_changed(store: &Store, account: &Account) -> Result<()> {
    let path = store
        .profile(account.provider, &account.label)?
        .join("usage-cache.json");
    // Invalid quota data has no backoff to clear and must not prevent token
    // refresh ahead of the poll that repairs the cache.
    let mut cache = read_cache(&path, true)?;
    // A failure recorded with its login's hash clears only if the login
    // really changed (and then entirely).
    if cache.auth_digest.is_some() {
        if clear_if_login_changed(store, account, &mut cache, now()) {
            store::json_write(&path, &cache)?;
        }
        return Ok(());
    }
    if cache.http_status == Some(401)
        || cache
            .error
            .as_deref()
            .is_some_and(|s| matches!(s, "http-401" | "refresh-invalid-grant" | "refresh-http-401"))
    {
        cache.next_poll_at = now();
        store::json_write(&path, &cache)?;
    }
    Ok(())
}

#[cfg(test)]
mod isolation_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn profile_credentials_and_caches_are_isolated() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let fake = temp.path().join("fake-claude");
        std::fs::write(
            &fake,
            "#!/bin/sh\nset -eu\n\
             if grep -q '\"synthetic-token-0\"' \"$CLAUDE_CONFIG_DIR/.credentials.json\"; then\n\
               pct=10\n\
             elif grep -q '\"synthetic-token-1\"' \"$CLAUDE_CONFIG_DIR/.credentials.json\"; then\n\
               pct=40\n\
             else\n\
               exit 1\n\
             fi\n\
             printf '{\"type\":\"assistant\",\"local_command_run\":{\"command\":\"usage\",\"args\":\"\"},\"usage_report\":{\"rate_limits\":{\"limits\":[{\"kind\":\"session\",\"group\":\"session\",\"percent\":%s,\"resets_at\":null,\"scope\":null},{\"kind\":\"weekly_all\",\"group\":\"weekly\",\"percent\":99,\"resets_at\":null,\"scope\":null}]}}}\\n' \"$pct\"\n\
             printf '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"num_turns\":0,\"local_command\":\"usage\",\"result\":\"ok\"}\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();

        let accounts: Vec<_> = ["one", "two"]
            .map(|label| Account {
                provider: Provider::Claude,
                label: label.into(),
            })
            .into();
        let mut state = store.load().unwrap();
        state.accounts = accounts.clone();
        state.active.insert(Provider::Claude, "one".into());
        store.save(&state).unwrap();
        for (index, account) in accounts.iter().enumerate() {
            let profile = store.profile(account.provider, &account.label).unwrap();
            store::json_write(&profile.join(".credentials.json"), &serde_json::json!({"claudeAiOauth":{"accessToken":format!("synthetic-token-{index}")}})).unwrap();
            let cached = cached_with(&store, account, 1000, |path| {
                assert_eq!(path, profile);
                crate::claude_usage::fetch_claude_with_options(
                    path,
                    Some(&fake),
                    Duration::from_secs(5),
                    1000,
                )
            })
            .unwrap();
            assert_eq!(
                cached.usage.windows[0].used_percent,
                10.0 + index as f64 * 30.0
            );
            assert_eq!(cached.used(1000), Some(99.0));
        }
        for (index, account) in accounts.iter().enumerate() {
            let cached = cached_with(&store, account, 1001, |_| {
                panic!("must use this profile's cache")
            })
            .unwrap();
            assert_eq!(
                cached.usage.windows[0].used_percent,
                10.0 + index as f64 * 30.0
            );
        }
    }
}

#[cfg(test)]
mod agy_tests {
    use super::*;
    use serde_json::json;

    fn response() -> Value {
        let bucket = |id, window, remaining, time| json!({"id": id, "window": window, "remaining_fraction": remaining, "reset_time": time});
        json!({
            "status": "SUCCESS",
            "conversation_id": "",
            "num_turns": 0,
            "command": {"name": "usage", "data": {"groups": [
                {"name":"Gemini Models", "buckets": [
                    bucket("gemini-weekly", "weekly", 0.75, "2099-01-02T00:00:00Z"),
                    bucket("gemini-5h", "5h", 0.0, "2099-01-01T01:00:00Z"),
                ]},
                {"name":"Claude and GPT models", "buckets": [
                    bucket("3p-weekly", "weekly", 1.0, "2099-01-03T00:00:00Z"),
                    bucket("3p-5h", "5h", 0.33333, "2099-01-01T02:00:00Z"),
                ]},
            ]}}
        })
    }

    #[test]
    fn native_quota_preserves_bucket_ids_percentages_and_reset_times() {
        let usage = parse_agy(&response()).unwrap();
        let json = serde_json::to_value(usage).unwrap();
        let windows = json["windows"].as_array().unwrap();
        let expected = [
            ("gemini-weekly", 25.0, 10080, 4_070_995_200_u64),
            ("gemini-5h", 100.0, 300, 4_070_912_400),
            ("3p-weekly", 0.0, 10080, 4_071_081_600),
            ("3p-5h", 66.667, 300, 4_070_916_000),
        ];
        assert_eq!(windows.len(), expected.len());
        for (window, (name, percent, minutes, reset)) in windows.iter().zip(expected) {
            assert_eq!(window["name"], name);
            assert!((window["used_percent"].as_f64().unwrap() - percent).abs() < 0.000001);
            assert_eq!(window["duration_minutes"], minutes);
            assert_eq!(window["resets_at"], reset);
            assert!(window.get("codex_slot").is_none());
        }
    }

    /// What agy 1.5.x returns: an unused bucket's window has not started,
    /// and its reset_time is the Unix epoch (as agy 1.5 returns it).
    fn native_like(gemini_remaining: f64) -> Value {
        let bucket = |id, window, remaining, time| json!({"id": id, "window": window, "remaining_fraction": remaining, "reset_time": time});
        json!({
            "status": "SUCCESS",
            "conversation_id": "",
            "num_turns": 0,
            "command": {"name": "usage", "data": {"groups": [
                {"name":"Gemini Models", "buckets": [
                    bucket("gemini-weekly", "weekly", gemini_remaining, "2099-01-02T00:00:00Z"),
                    bucket("gemini-5h", "5h", 1.0, "2099-01-01T01:00:00Z"),
                ]},
                {"name":"Claude and GPT models", "buckets": [
                    bucket("3p-weekly", "weekly", 1.0, "1970-01-01T00:00:00Z"),
                    bucket("3p-5h", "5h", 1.0, "1970-01-01T00:00:00Z"),
                ]},
            ]}}
        })
    }

    #[test]
    fn an_epoch_reset_time_is_a_window_not_yet_started() {
        let usage = parse_agy(&native_like(0.0)).unwrap();
        let resets: Vec<_> = usage.windows.iter().map(|w| w.resets_at).collect();
        assert_eq!(
            resets,
            [Some(4_070_995_200), Some(4_070_912_400), None, None]
        );
        // A known reading, not "availability unknown": the exhausted weekly
        // window counts.
        assert_eq!(usage.used(1_800_000_000), Some(100.0));
        let cached = updated(Cached::default(), Ok(usage), 1_800_000_000);
        assert_eq!(cached.reason(1_800_000_000), Reason::Fresh);
        assert_eq!(cached.used(1_800_000_000), Some(100.0));
    }

    /// An unstarted bucket that says it has nothing left carries no reset to
    /// wait for: unknown, so it neither blocks the account until "no reset"
    /// nor counts as 100% used.
    #[test]
    fn an_unstarted_bucket_at_zero_is_unknown_not_a_limit_without_reset() {
        let mut v = native_like(0.24);
        v["command"]["data"]["groups"][1]["buckets"][0]["remaining_fraction"] = json!(0.0);
        let usage = parse_agy(&v).unwrap();
        assert!(usage.windows.iter().all(|w| w.name != "3p-weekly"));
        let at = 1_800_000_000;
        let cached = updated(Cached::default(), Ok(usage), at);
        assert_eq!(cached.limit_block(at), None);
        assert_eq!(cached.used(at).map(f64::round), Some(76.0));
    }

    /// A started window whose reset has passed still makes the reading
    /// obsolete, next to an unstarted one.
    #[test]
    fn a_passed_reset_beside_an_unstarted_bucket_is_reset_passed() {
        let mut v = native_like(0.24);
        v["command"]["data"]["groups"][0]["buckets"][1]["reset_time"] =
            json!("2027-01-01T00:00:00Z");
        let usage = parse_agy(&v).unwrap();
        let at = 1_800_000_000;
        let cached = updated(Cached::default(), Ok(usage), at - 100);
        assert_eq!(cached.reason(at), Reason::ResetPassed);
        assert_eq!(cached.used(at), None);
    }

    /// Caches written before the parse fix hold agy's epoch as resets_at 0
    /// (as every agy cache did): reading one upgrades it the same way.
    #[test]
    fn a_cached_agy_epoch_reset_is_upgraded_on_read() {
        let at = 1_800_000_000;
        let w = |name: &str, used: f64, reset: u64| json!({"name":name,"used_percent":used,"resets_at":reset,"duration_minutes":10080});
        let cached: Cached = serde_json::from_value(json!({
        "fetched_at": at - 20, "next_poll_at": at + 160, "last_attempt": at - 20,
        "usage": {"windows": [
            w("gemini-weekly", 100.0, 4_070_995_200), w("3p-5h", 0.0, 0), w("3p-weekly", 100.0, 0),
            // Not an agy bucket: left exactly as stored.
            w("weekly", 10.0, 0),
        ]}}))
        .unwrap();
        let names: Vec<_> = cached
            .usage
            .windows
            .iter()
            .map(|w| (w.name.as_str(), w.resets_at))
            .collect();
        assert_eq!(
            names,
            [
                ("gemini-weekly", Some(4_070_995_200)),
                ("3p-5h", None),
                ("weekly", Some(0))
            ]
        );
    }

    /// All three views (status, list, usage) render through display::render.
    #[test]
    fn a_fresh_reading_with_unstarted_buckets_is_not_availability_unknown() {
        let at = 1_800_000_000;
        let usage = parse_agy(&native_like(0.24)).unwrap();
        let cached = updated(Cached::default(), Ok(usage), at);
        let identity = crate::identity::Identity::default();
        for compact in [false, true] {
            let text = crate::display::render(
                &[crate::display::Row {
                    provider: "agy",
                    label: "synthetic",
                    active: true,
                    reserved: false,
                    identity: &identity,
                    duplicates: &[],
                    cached: &cached,
                }],
                compact,
                120,
                false,
                at + 5,
            );
            assert!(!text.contains("availability unknown"), "{text}");
            assert!(text.contains("gemini-weekly"), "{text}");
        }
    }

    /// The default at 99% of its weekly Gemini window, threshold 90%: the
    /// choice moves to an account with room, not to one at 76%.
    #[test]
    fn a_default_at_99_percent_falls_back_to_a_healthy_account() {
        let at = 1_800_000_000;
        let account = |label: &str| Account {
            provider: Provider::Agy,
            label: label.into(),
        };
        let entry = |label: &str, remaining: f64| {
            let usage = parse_agy(&native_like(remaining)).unwrap();
            (account(label), updated(Cached::default(), Ok(usage), at))
        };
        let entries = vec![
            entry("default", 0.01),
            entry("busy", 0.24),
            entry("healthy", 1.0),
        ];
        let settings = store::Auto::default();
        assert_eq!(settings.threshold, 90.0);
        let chosen = choose("default", &entries, &settings, at, false, None).unwrap();
        assert_eq!(chosen.label, "healthy");
        // At 100% it is exhausted: a forced switch, even within the 5-minute
        // hold after the last switch.
        let mut entries = entries;
        entries[0] = entry("default", 0.0);
        let held = store::Auto {
            last_switch: at - 10,
            ..store::Auto::default()
        };
        let chosen = choose("default", &entries, &held, at, true, None).unwrap();
        assert_eq!(chosen.label, "healthy");
    }

    #[test]
    fn agy_rejects_partial_or_non_native_quota_results() {
        for (path, value) in [
            ("/num_turns", json!(1)),
            ("/conversation_id", json!("not-empty")),
            ("/command/name", json!("model")),
            ("/command/data/groups/0/buckets/0/id", json!("3p-weekly")),
            (
                "/command/data/groups/0/buckets/0/remaining_fraction",
                json!(-0.1),
            ),
            (
                "/command/data/groups/0/buckets/0/remaining_fraction",
                Value::Null,
            ),
            (
                "/command/data/groups/0/buckets/0/reset_time",
                json!("next week"),
            ),
        ] {
            let mut result = response();
            *result.pointer_mut(path).unwrap() = value;
            assert_eq!(
                parse_agy(&result).unwrap_err().kind,
                "agy-usage-invalid-response"
            );
        }
    }

    #[test]
    fn disabled_and_empty_results_do_not_invent_percentages() {
        let mut result = response();
        result["command"]["data"]["groups"] = json!([
            {"buckets": [{"id":"gemini-5h", "disabled":true}]},
        ]);
        assert_eq!(parse_agy(&result).unwrap_err().kind, "agy-usage-no-windows");
    }

    #[test]
    fn expired_access_keeps_quota_as_last_known() {
        let old = updated(Cached::default(), parse_agy(&response()), 10_000);
        let stale = updated(
            old.clone(),
            Err(Failure::new("agy-usage-access-expired")),
            10_020,
        );
        assert_eq!(stale.fetched_at, old.fetched_at);
        assert_eq!(stale.reason(10_020), Reason::Error);
        assert_eq!(
            serde_json::to_value(stale.usage).unwrap(),
            serde_json::to_value(old.usage).unwrap()
        );
    }
}

#[cfg(test)]
mod reason_tests {
    use super::*;

    const AT: u64 = 100_000;

    fn window(used: f64, reset: Option<u64>) -> Window {
        Window {
            name: "weekly".into(),
            used_percent: used,
            resets_at: reset,
            duration_minutes: Some(10080),
            codex_slot: None,
        }
    }
    fn reading(fetched_at: u64, windows: Vec<Window>) -> Cached {
        Cached {
            usage: Usage {
                windows,
                ..Default::default()
            },
            fetched_at,
            ..Default::default()
        }
    }

    #[test]
    fn every_reason_and_only_fresh_is_usable() {
        let fresh = reading(AT - 10, vec![window(40.0, Some(AT + 60))]);
        let mut error = fresh.clone();
        error.error = Some("http-401".into());
        let never = Cached::default();
        let stale = reading(AT - STALE_AFTER - 1, vec![window(40.0, None)]);
        let reset = reading(AT - 10, vec![window(100.0, Some(AT))]);
        let empty = reading(AT - 10, Vec::new());
        let old = reading(AT - 60, vec![window(100.0, Some(AT + 600))]);
        let unverified = updated(old, Ok(Usage::default()), AT - 10);
        assert!(!unverified.unverified_limits.is_empty());
        let cases = [
            (fresh, Reason::Fresh, Some(10)),
            (error, Reason::Error, Some(10)),
            (never, Reason::NeverFetched, None),
            (stale, Reason::Stale, Some(STALE_AFTER + 1)),
            (reset, Reason::ResetPassed, Some(10)),
            (empty, Reason::NoWindows, Some(10)),
            (unverified, Reason::UnverifiedLimit, Some(10)),
        ];
        for (cache, reason, age) in cases {
            assert_eq!(cache.reason(AT), reason);
            assert_eq!(cache.age(AT), age, "{reason:?}");
            // The reason agrees with what selection uses.
            assert_eq!(
                cache.used(AT).is_some(),
                reason == Reason::Fresh,
                "{reason:?}"
            );
        }
    }

    #[test]
    fn reasons_serialize_as_the_documented_strings() {
        let names: Vec<_> = [
            Reason::Fresh,
            Reason::NeverFetched,
            Reason::Error,
            Reason::UnverifiedLimit,
            Reason::Stale,
            Reason::ResetPassed,
            Reason::NoWindows,
        ]
        .iter()
        .map(|r| serde_json::to_value(r).unwrap())
        .collect();
        assert_eq!(
            names,
            [
                "fresh",
                "never-fetched",
                "error",
                "unverified-limit",
                "stale",
                "reset-passed",
                "no-windows"
            ]
        );
    }
}
#[cfg(test)]
mod polling_tests {
    use super::*;

    fn reading() -> Usage {
        Usage {
            windows: vec![Window {
                name: "five_hour".into(),
                used_percent: 10.0,
                resets_at: None,
                duration_minutes: Some(300),
                codex_slot: None,
            }],
            ..Usage::default()
        }
    }

    #[test]
    fn polling_interval_is_shared_and_keeps_the_cached_reading_usable() {
        for interval in [store::DEFAULT_POLL_INTERVAL_SECONDS, 1800] {
            let temp = tempfile::tempdir().unwrap();
            let mut store = Store::open(temp.path().join("store")).unwrap();
            store.polling.interval_seconds = interval;
            let account = Account {
                provider: Provider::Claude,
                label: "synthetic".into(),
            };
            let mut state = store.load().unwrap();
            state.accounts.push(account.clone());
            store.save(&state).unwrap();
            let start = 10_000;
            let first = cached_with(&store, &account, start, |_| Ok(reading())).unwrap();
            assert_eq!(first.next_poll_at, start + interval);
            assert_eq!(first.used(start + interval - 1), Some(10.0));
            assert_eq!(first.reason(start + interval - 1), Reason::Fresh);
            // A separate store handle uses the persisted deadline.
            let reopened = Store::open(store.root.clone()).unwrap();
            cached_with(&reopened, &account, start + interval - 1, |_| {
                panic!("early poll")
            })
            .unwrap();
            let next = cached_with(&store, &account, start + interval, |_| Ok(reading())).unwrap();
            assert_eq!(next.fetched_at, start + interval);
            assert_eq!(
                crate::reset::monitor_wait(&store, Provider::Claude, start),
                interval
            );
        }
    }

    #[test]
    fn polling_429_waits_for_interval_or_longer_retry_after() {
        for (retry, expected) in [(0, 1800), (60, 1800), (7200, 7200)] {
            let entry = updated_with_interval(
                Cached::default(),
                Err(Failure::http(429, retry)),
                1000,
                1800,
            );
            assert_eq!(entry.next_poll_at, 1000 + expected);
            assert_eq!(entry.usage_retry_until, 1000 + expected);
        }
    }
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    fn reading(used: f64) -> Usage {
        Usage {
            windows: vec![Window {
                name: "five_hour".into(),
                used_percent: used,
                resets_at: None,
                duration_minutes: Some(300),
                codex_slot: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn writes_made_during_a_fetch_are_kept() {
        let at = 10_000;
        let snapshot = Cached {
            next_poll_at: at,
            ..Cached::default()
        };
        // Nothing changed meanwhile: the fetch's result as is.
        let plain = merged(&snapshot, snapshot.clone(), Ok(reading(5.0)), at, TTL);
        assert_eq!(plain.used(at), Some(5.0));
        assert_eq!(plain.next_poll_at, at + TTL);
        // The provider reported a limit meanwhile (mark_limited): kept over
        // a reading that predates it.
        let mut limited = snapshot.clone();
        limited.error = Some("provider-limit".into());
        limited.next_poll_at = at + 2 * TTL;
        let kept = merged(&snapshot, limited, Ok(reading(5.0)), at, TTL);
        assert_eq!(kept.error.as_deref(), Some("provider-limit"));
        assert_eq!(kept.next_poll_at, at + 2 * TTL);
        // The login rotated meanwhile (credentials_changed lowered the next
        // poll): a failure, possibly with the old token, retries at once.
        let mut stale = snapshot.clone();
        stale.error = Some("http-401".into());
        stale.next_poll_at = at + 900;
        let mut rotated = stale.clone();
        rotated.next_poll_at = at;
        let retried = merged(&stale, rotated, Err(Failure::http(401, 0)), at, TTL);
        assert_eq!(retried.next_poll_at, at);
        // Without that, a failure backs off as usual.
        let backed = merged(&stale, stale.clone(), Err(Failure::http(401, 0)), at, TTL);
        assert!(backed.next_poll_at > at);
    }
}
#[cfg(test)]
mod rotation_tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

    /// A profile whose Codex access token (a synthetic JWT) expires at `exp`.
    fn codex_profile(exp: u64) -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let payload = URL_SAFE_NO_PAD.encode(format!("{{\"exp\":{exp}}}"));
        store::json_write(
            &t.path().join("auth.json"),
            &serde_json::json!({"tokens":{"access_token":format!("e30.{payload}.sig"),"refresh_token":"synthetic-r"}}),
        )
        .unwrap();
        t
    }

    #[test]
    fn only_auth_failures_force_a_rotation() {
        let at = 10_000;
        let live = codex_profile(at + 3600);
        let expired = codex_profile(at - 1);
        let unavailable = Failure::new("codex-rpc-unavailable");
        let warranted = |p: &tempfile::TempDir, f: &Failure| {
            refresh_warranted(Provider::Codex, p.path(), f, at)
        };
        // A new response shape, an early exit or "too many notifications"
        // all surface as codex-rpc-unavailable: no rotation while the
        // token is still valid.
        assert!(!warranted(&live, &unavailable));
        assert!(warranted(&expired, &unavailable));
        assert!(warranted(&live, &Failure::http(401, 0)));
        for kind in [
            "codex-rpc-timeout",
            "codex-rpc-start-failed",
            "usage-unavailable",
        ] {
            assert!(!warranted(&expired, &Failure::new(kind)), "{kind}");
        }
        assert!(!warranted(&live, &Failure::http(429, 60)));
        assert!(!warranted(&live, &Failure::http(500, 0)));
        // No readable login: nothing to judge by, so no rotation.
        let empty = tempfile::tempdir().unwrap();
        assert!(!warranted(&empty, &unavailable));
        // Claude: only an explicit 401.
        assert!(refresh_warranted(
            Provider::Claude,
            empty.path(),
            &Failure::http(401, 0),
            at
        ));
        assert!(!refresh_warranted(
            Provider::Claude,
            empty.path(),
            &unavailable,
            at
        ));
    }

    #[test]
    fn a_fetch_forces_a_refresh_only_when_warranted() {
        let codex = Account {
            provider: Provider::Codex,
            label: "synthetic".into(),
        };
        // (stored token expiry, the fetch's failure) -> forced refreshes.
        let forced = |exp: u64, failure: Failure| {
            let profile = codex_profile(exp);
            let forced = std::cell::Cell::new(0);
            let _ = fetch_refreshing(
                &codex,
                profile.path(),
                |force| {
                    forced.set(forced.get() + u32::from(force));
                    Ok(force)
                },
                |_| Err(failure),
            );
            forced.get()
        };
        let live = now() + 3600;
        assert_eq!(forced(live, Failure::new("codex-rpc-unavailable")), 0);
        assert_eq!(forced(live, Failure::new("codex-rpc-timeout")), 0);
        assert_eq!(forced(now() - 1, Failure::new("codex-rpc-unavailable")), 1);
        assert_eq!(forced(live, Failure::http(401, 0)), 1);
    }
}

#[cfg(test)]
mod fresh_read_tests {
    use super::*;

    #[test]
    fn a_fresh_read_never_waits_on_a_held_usage_lock() {
        // agy.5 review (b): an abandoned read still holding the per-login
        // fetch lock must not block the next confirming read.
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(t.path().join("store")).unwrap();
        let account = Account {
            provider: crate::provider::Provider::Codex,
            label: "one".into(),
        };
        let mut state = store.load().unwrap();
        state.accounts.push(account.clone());
        store.save(&state).unwrap();
        let profile = store.profile(account.provider, &account.label).unwrap();
        store::private_dir(&profile).unwrap();
        let _held = store
            .usage_lock(&account, std::time::Duration::ZERO)
            .unwrap()
            .expect("the abandoned read's lock");
        let at = now();
        let started = std::time::Instant::now();
        let fresh = fresh_read_with(&store, &account, at, |_| {
            Ok(Usage {
                windows: vec![Window {
                    name: "weekly".into(),
                    used_percent: 100.0,
                    resets_at: Some(at + 3600),
                    duration_minutes: Some(10080),
                    codex_slot: None,
                }],
                ..Default::default()
            })
        });
        assert_eq!(fresh.unwrap().windows[0].used_percent, 100.0);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }
}

#[cfg(test)]
mod fresh_commit_tests {
    use super::*;

    #[test]
    fn a_confirming_read_never_replaces_a_newer_reading() {
        // agy.6 review: an older confirming read finishing after a newer
        // 20% reading was stored neither replaces it nor confirms.
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(t.path().join("store")).unwrap();
        let account = Account {
            provider: crate::provider::Provider::Codex,
            label: "one".into(),
        };
        let mut state = store.load().unwrap();
        state.accounts.push(account.clone());
        store.save(&state).unwrap();
        let profile = store.profile(account.provider, &account.label).unwrap();
        store::private_dir(&profile).unwrap();
        let path = profile.join("usage-cache.json");
        let at = now();
        let window = |used: f64| Window {
            name: "weekly".into(),
            used_percent: used,
            resets_at: Some(at + 3600),
            duration_minutes: Some(10080),
            codex_slot: None,
        };
        let newer = Cached {
            usage: Usage {
                windows: vec![window(20.0)],
                ..Default::default()
            },
            fetched_at: at + 5,
            last_attempt: at + 5,
            next_poll_at: at + 185,
            ..Default::default()
        };
        let fresh = fresh_read_with(&store, &account, at, |_| {
            // A newer reading lands while this read runs.
            store::json_write(&path, &newer).unwrap();
            Ok(Usage {
                windows: vec![window(100.0)],
                ..Default::default()
            })
        });
        assert!(fresh.is_none(), "no confirmation from the older read");
        let kept: Cached = store::json_read(&path).unwrap();
        assert_eq!(
            kept.usage.windows[0].used_percent, 20.0,
            "the newer reading stays"
        );

        // And an ordinary fetch that began before a confirming read never
        // writes its older reading over it (agy.7 review M1).
        let stale = Cached {
            fetched_at: at - 600,
            last_attempt: at - 600,
            next_poll_at: at - 1,
            ..Default::default()
        };
        store::json_write(&path, &stale).unwrap();
        let ordinary = cached_mode_with(&store, &account, at, true, |_| {
            // The confirming read lands during the ordinary fetch.
            store::json_write(
                &path,
                &Cached {
                    fetched_at: at + 1,
                    last_attempt: at + 1,
                    ..newer.clone()
                },
            )
            .unwrap();
            Ok(Usage {
                windows: vec![window(100.0)],
                ..Default::default()
            })
        })
        .unwrap();
        assert_eq!(ordinary.usage.windows[0].used_percent, 20.0);
        let kept: Cached = store::json_read(&path).unwrap();
        assert_eq!(
            kept.usage.windows[0].used_percent, 20.0,
            "the confirming read stays"
        );
    }
}

#[cfg(test)]
mod read_contract_tests {
    use super::*;

    fn read(extra: serde_json::Value) -> Usage {
        let mut v = serde_json::json!({"rateLimits":{"primary":{"usedPercent":10,"windowDurationMins":300,"resetsAt":2000000000}}});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        parse_codex(&v).unwrap()
    }

    #[test]
    fn ordinary_usage_permission_is_kept_as_reported() {
        assert_eq!(
            read(serde_json::json!({})).ordinary_usage,
            OrdinaryUsage::NotReported
        );
        let null = read(serde_json::json!({"ordinaryUsageAllowed": null}));
        assert_eq!(null.ordinary_usage, OrdinaryUsage::Unknown);
        assert!(!null.ordinary_usage.permits_recovery());
        let denied = read(serde_json::json!({"ordinaryUsageAllowed": false}));
        assert_eq!(denied.ordinary_usage, OrdinaryUsage::Denied);
        assert!(!denied.ordinary_usage.permits_recovery());
        let allowed = read(serde_json::json!({"ordinaryUsageAllowed": true}));
        assert!(allowed.ordinary_usage.permits_recovery());
        assert!(OrdinaryUsage::NotReported.permits_recovery());
    }

    #[test]
    fn credit_details_null_and_empty_stay_distinct() {
        let counted =
            read(serde_json::json!({"rateLimitResetCredits":{"availableCount":2,"credits":null}}));
        assert_eq!(counted.available_usage_resets, Some(2));
        assert!(!counted.reset_credits_listed);
        let empty =
            read(serde_json::json!({"rateLimitResetCredits":{"availableCount":0,"credits":[]}}));
        assert!(empty.reset_credits_listed && empty.reset_credits.is_empty());
        let none = read(serde_json::json!({}));
        assert_eq!(none.available_usage_resets, None);
        assert!(!none.reset_credits_listed);
    }
}
#[cfg(test)]
mod permission_selection_tests {
    use super::*;

    #[test]
    fn a_denied_or_unknown_permission_is_never_chosen() {
        let at = 1_800_000_000;
        let reading = |used: f64, ordinary: OrdinaryUsage| Cached {
            usage: Usage {
                windows: vec![Window {
                    name: "weekly".into(),
                    used_percent: used,
                    resets_at: Some(at + 86_400),
                    duration_minutes: Some(10080),
                    codex_slot: Some(1),
                }],
                ordinary_usage: ordinary,
                ..Default::default()
            },
            fetched_at: at,
            ..Default::default()
        };
        let account = |label: &str| Account {
            provider: Provider::Codex,
            label: label.into(),
        };
        let settings = store::Auto::default();
        for (ordinary, chosen) in [
            (OrdinaryUsage::Allowed, true),
            (OrdinaryUsage::NotReported, true),
            (OrdinaryUsage::Denied, false),
            (OrdinaryUsage::Unknown, false),
        ] {
            let entries = vec![
                (
                    account("current"),
                    reading(100.0, OrdinaryUsage::NotReported),
                ),
                (account("other"), reading(5.0, ordinary)),
            ];
            let pick = choose("current", &entries, &settings, at, true, None);
            assert_eq!(pick.is_some(), chosen, "{ordinary:?}");
        }
    }
}
