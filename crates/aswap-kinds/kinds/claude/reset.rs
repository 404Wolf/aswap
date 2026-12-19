//! Reset times as the usage screen writes them: ISO 8601, relative
//! (`in 2h 15m`), or a local date and time with its time zone
//! (`Dec 15, 1:59pm (America/New_York)`), resolved to Unix seconds.
//! Ported from the legacy `claude_usage.rs`.
use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeZone, Utc};

/// Parses a reset time specification at Unix time `now`:
/// - ISO 8601 / RFC 3339 (`2099-01-05T13:59:59Z`)
/// - Relative duration (`in 2h 15m`, `in 45m`, `in 3d 4h`, `in 2 hours 15 minutes`)
/// - Absolute time or date+time (`3pm (UTC)`, `Dec 15, 1:59pm (America/New_York)`,
///   `Dec 15 at 2pm (UTC)`, `Dec 15, 2099, 8:59am (America/New_York)`)
pub(super) fn parse_reset_spec(spec: &str, now: u64) -> Option<u64> {
    let spec = spec.trim().trim_end_matches('.');
    if spec.is_empty() {
        return None;
    }

    // 1. ISO 8601 / RFC 3339.
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(spec) {
        return u64::try_from(dt.timestamp()).ok();
    }

    let lower = spec.to_ascii_lowercase();

    // 2. Relative duration: `in 2h 15m`, `in 1 day 3 hours`, etc.
    if let Some(rel) = lower.strip_prefix("in ") {
        let secs = parse_relative_duration(rel)?;
        return Some(now.saturating_add(secs));
    }

    // 3. Absolute date/time with optional `(Timezone)` suffix.
    let (body, tz_name) = split_timezone(spec);
    let body = body.trim().trim_end_matches(',').trim();
    let now_dt = Utc.timestamp_opt(now as i64, 0).single()?;

    // Parse optional month+day (+ optional year), then time.
    let tokens: Vec<&str> = body
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("at"))
        .collect();
    if tokens.is_empty() {
        return None;
    }

    if let Some(month) = parse_month(tokens[0]) {
        let day_str = tokens
            .get(1)?
            .trim_end_matches(|c: char| c.is_ascii_alphabetic());
        let day: u32 = day_str.parse().ok()?;
        let (explicit_year, time_tok) = match tokens.len() {
            3 => (None, tokens[2]),
            4 => (Some(tokens[2].parse::<i32>().ok()?), tokens[3]),
            _ => return None,
        };
        let (hour, minute) = parse_clock_time(time_tok)?;
        if let Some(year) = explicit_year {
            let naive = NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, minute, 0)?;
            return resolve_local_to_utc(naive, tz_name);
        }
        // Choose the year closest to `now` (handling Dec -> Jan rollover while
        // preserving recently-passed resets within the past 180 days).
        let base_year = now_dt.year();
        let mut best: Option<(i64, u64)> = None;
        for year in [base_year - 1, base_year, base_year + 1] {
            let Some(date) = NaiveDate::from_ymd_opt(year, month, day) else {
                continue;
            };
            let Some(naive) = date.and_hms_opt(hour, minute, 0) else {
                continue;
            };
            let Some(ts) = resolve_local_to_utc(naive, tz_name) else {
                continue;
            };
            let diff = ts as i64 - now as i64;
            let score = diff.abs();
            if best.is_none_or(|(best_score, _)| score < best_score) {
                best = Some((score, ts));
            }
        }
        return best.map(|(_, ts)| ts);
    }

    // Time-only specification (e.g. `3pm (America/New_York)` or `14:30 (UTC)`).
    // Evaluate local calendar days around UTC `now` (`-1`, `0`, `+1`, `+2`) so
    // UTC-vs-local date boundaries and DST transition nights never skip a day.
    if tokens.len() == 1 {
        let (hour, minute) = parse_clock_time(tokens[0])?;
        let base_date = now_dt.date_naive();
        return [-1i64, 0, 1, 2]
            .into_iter()
            .filter_map(|delta| {
                let date = base_date + chrono::Duration::days(delta);
                let naive = date.and_hms_opt(hour, minute, 0)?;
                resolve_local_to_utc(naive, tz_name)
            })
            .filter(|&ts| ts > now)
            .min();
    }

    None
}

fn split_timezone(spec: &str) -> (&str, &str) {
    if let Some(open) = spec.rfind('(')
        && let Some(close) = spec[open..].find(')')
    {
        let tz = spec[open + 1..open + close].trim();
        return (spec[..open].trim(), tz);
    }
    // Check for trailing bare `UTC` / `GMT` / `EST` / `EDT` etc.
    if let Some((head, tail)) = spec.rsplit_once(char::is_whitespace)
        && is_known_tz_token(tail)
    {
        return (head.trim(), tail.trim());
    }
    (spec, "UTC")
}

fn is_known_tz_token(tok: &str) -> bool {
    matches!(
        tok.to_ascii_uppercase().as_str(),
        "UTC"
            | "GMT"
            | "Z"
            | "EST"
            | "EDT"
            | "CST"
            | "CDT"
            | "MST"
            | "MDT"
            | "PST"
            | "PDT"
            | "BST"
            | "CET"
            | "CEST"
            | "JST"
    ) || tok.contains('/')
}

fn parse_relative_duration(text: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut matched = false;
    let tokens: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty() && *t != "and")
        .collect();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        let num_end = tok.find(|c: char| !c.is_ascii_digit()).unwrap_or(tok.len());
        if num_end == 0 {
            return None;
        }
        let value: u64 = tok[..num_end].parse().ok()?;
        let unit = if num_end < tok.len() {
            &tok[num_end..]
        } else {
            i += 1;
            *tokens.get(i)?
        };
        let mult = match unit {
            "d" | "day" | "days" => 86_400,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            _ => return None,
        };
        total = total.checked_add(value.checked_mul(mult)?)?;
        matched = true;
        i += 1;
    }
    matched.then_some(total)
}

fn parse_month(tok: &str) -> Option<u32> {
    match tok.trim_end_matches('.').to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn parse_clock_time(tok: &str) -> Option<(u32, u32)> {
    let lower = tok.trim().to_ascii_lowercase();
    let (core, meridiem) = if let Some(c) = lower.strip_suffix("am") {
        (c, Some(false))
    } else if let Some(c) = lower.strip_suffix("pm") {
        (c, Some(true))
    } else {
        (lower.as_str(), None)
    };

    let (mut hour, minute) = match core.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (core.parse::<u32>().ok()?, 0),
    };
    if minute >= 60 {
        return None;
    }
    match meridiem {
        Some(false) => {
            if hour == 0 || hour > 12 {
                return None;
            }
            if hour == 12 {
                hour = 0;
            }
        }
        Some(true) => {
            if hour == 0 || hour > 12 {
                return None;
            }
            if hour != 12 {
                hour += 12;
            }
        }
        None => {
            if hour >= 24 {
                return None;
            }
        }
    }
    Some((hour, minute))
}

fn resolve_local_to_utc(local: NaiveDateTime, tz: &str) -> Option<u64> {
    let offset = timezone_offset_seconds(tz, local)?;
    let utc = local - chrono::Duration::seconds(offset as i64);
    u64::try_from(utc.and_utc().timestamp()).ok()
}

/// Resolve timezone offset (seconds east of UTC) for UTC, numeric offsets,
/// common abbreviations, and major IANA zones (including US & EU DST rules).
fn timezone_offset_seconds(tz: &str, local: NaiveDateTime) -> Option<i32> {
    let tz = tz.trim();
    if tz.is_empty()
        || tz.eq_ignore_ascii_case("utc")
        || tz.eq_ignore_ascii_case("gmt")
        || tz.eq_ignore_ascii_case("z")
        || tz.eq_ignore_ascii_case("etc/utc")
        || tz.eq_ignore_ascii_case("etc/gmt")
    {
        return Some(0);
    }

    // Numeric offset: `+HH:MM`, `-HH:MM`, `+HHMM`, `-HHMM`, `UTC+2`, `GMT-5`.
    let numeric = tz
        .strip_prefix("UTC")
        .or_else(|| tz.strip_prefix("utc"))
        .or_else(|| tz.strip_prefix("GMT"))
        .or_else(|| tz.strip_prefix("gmt"))
        .unwrap_or(tz);
    if let Some(sign) = numeric
        .starts_with('+')
        .then_some(1)
        .or_else(|| numeric.starts_with('-').then_some(-1))
    {
        let rest = &numeric[1..];
        let (h, m) = if let Some((h, m)) = rest.split_once(':') {
            (h.parse::<i32>().ok()?, m.parse::<i32>().ok()?)
        } else if rest.len() == 4 {
            (
                rest[..2].parse::<i32>().ok()?,
                rest[2..].parse::<i32>().ok()?,
            )
        } else if rest.len() <= 2 {
            (rest.parse::<i32>().ok()?, 0)
        } else {
            return None;
        };
        if h <= 14 && m < 60 {
            return Some(sign * (h * 3600 + m * 60));
        }
        return None;
    }

    match tz.to_ascii_uppercase().as_str() {
        "EST" => return Some(-5 * 3600),
        "EDT" => return Some(-4 * 3600),
        "CST" => return Some(-6 * 3600),
        "CDT" => return Some(-5 * 3600),
        "MST" => return Some(-7 * 3600),
        "MDT" => return Some(-6 * 3600),
        "PST" => return Some(-8 * 3600),
        "PDT" => return Some(-7 * 3600),
        "BST" => return Some(3600),
        "CET" => return Some(3600),
        "CEST" => return Some(2 * 3600),
        "JST" => return Some(9 * 3600),
        _ => {}
    }

    match tz {
        "America/New_York" | "America/Detroit" | "America/Toronto" | "US/Eastern" => {
            Some(if in_us_dst(local) {
                -4 * 3600
            } else {
                -5 * 3600
            })
        }
        "America/Chicago" | "US/Central" => Some(if in_us_dst(local) {
            -5 * 3600
        } else {
            -6 * 3600
        }),
        "America/Denver" | "US/Mountain" => Some(if in_us_dst(local) {
            -6 * 3600
        } else {
            -7 * 3600
        }),
        "America/Phoenix" => Some(-7 * 3600),
        "America/Los_Angeles" | "America/Vancouver" | "US/Pacific" => Some(if in_us_dst(local) {
            -7 * 3600
        } else {
            -8 * 3600
        }),
        "America/Anchorage" => Some(if in_us_dst(local) {
            -8 * 3600
        } else {
            -9 * 3600
        }),
        "Pacific/Honolulu" => Some(-10 * 3600),
        "Europe/London" => Some(if in_eu_dst(local, 0) { 3600 } else { 0 }),
        "Europe/Berlin" | "Europe/Paris" | "Europe/Amsterdam" | "Europe/Zurich" => {
            Some(if in_eu_dst(local, 1) { 2 * 3600 } else { 3600 })
        }
        "Asia/Tokyo" => Some(9 * 3600),
        "Asia/Singapore" | "Asia/Shanghai" => Some(8 * 3600),
        _ => None,
    }
}

/// US DST: second Sunday in March at 02:00 local -> first Sunday in November at 02:00 local.
fn in_us_dst(local: NaiveDateTime) -> bool {
    let year = local.year();
    let Some(start_day) = nth_sunday(year, 3, 2) else {
        return false;
    };
    let Some(end_day) = nth_sunday(year, 11, 1) else {
        return false;
    };
    let start = start_day.and_hms_opt(2, 0, 0).unwrap();
    let end = end_day.and_hms_opt(2, 0, 0).unwrap();
    local >= start && local < end
}

/// EU DST: last Sunday in March at 01:00 UTC -> last Sunday in October at 01:00 UTC.
fn in_eu_dst(local: NaiveDateTime, std_offset_hours: i64) -> bool {
    let year = local.year();
    let Some(start_day) = last_sunday(year, 3) else {
        return false;
    };
    let Some(end_day) = last_sunday(year, 10) else {
        return false;
    };
    let start = start_day
        .and_hms_opt((1 + std_offset_hours) as u32, 0, 0)
        .unwrap();
    let end = end_day
        .and_hms_opt((2 + std_offset_hours) as u32, 0, 0)
        .unwrap();
    local >= start && local < end
}

fn nth_sunday(year: i32, month: u32, nth: u32) -> Option<NaiveDate> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let offset = (7 - first.weekday().num_days_from_sunday()) % 7;
    first.checked_add_days(chrono::Days::new(u64::from(offset + 7 * (nth - 1))))
}

fn last_sunday(year: i32, month: u32) -> Option<NaiveDate> {
    let next_month = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)?
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)?
    };
    let last = next_month.pred_opt()?;
    let offset = last.weekday().num_days_from_sunday();
    last.checked_sub_days(chrono::Days::new(u64::from(offset)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> u64 {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0)
            .unwrap()
            .timestamp() as u64
    }

    #[test]
    fn relative_absolute_and_iso_resets() {
        let now = utc(2099, 1, 10, 4, 0);
        assert_eq!(
            parse_reset_spec("in 2h 15m", now),
            Some(now + 2 * 3600 + 15 * 60)
        );
        assert_eq!(
            parse_reset_spec("in 1 day 3 hours", now),
            Some(now + 27 * 3600)
        );
        assert_eq!(parse_reset_spec("in soon", now), None);
        // Jan 15 08:59 EST (UTC-5).
        assert_eq!(
            parse_reset_spec("Jan 15, 8:59am (America/New_York)", now),
            Some(utc(2099, 1, 15, 13, 59))
        );
        // Jan 10 04:00Z is Jan 9 23:00 EST: the next 3pm EST is Jan 10 20:00Z.
        assert_eq!(
            parse_reset_spec("3pm (America/New_York)", now),
            Some(utc(2099, 1, 10, 20, 0))
        );
        assert_eq!(
            parse_reset_spec("Dec 15, 2099, 8:59am (UTC)", now),
            Some(utc(2099, 12, 15, 8, 59))
        );
        assert_eq!(
            parse_reset_spec("Jan 12 at 2pm UTC", now),
            Some(utc(2099, 1, 12, 14, 0))
        );
        assert_eq!(
            parse_reset_spec("14:30 (+02:00)", now),
            Some(utc(2099, 1, 10, 12, 30))
        );
        assert_eq!(
            parse_reset_spec("2099-01-05T14:00:00Z", now),
            Some(4_071_304_800)
        );
        assert_eq!(parse_reset_spec("3pm (Mars/Olympus)", now), None);
        assert_eq!(parse_reset_spec("", now), None);
        assert_eq!(parse_reset_spec("13pm", now), None);
    }

    #[test]
    fn year_rollover_and_daylight_saving() {
        let late_dec = utc(2098, 12, 29, 20, 0);
        assert_eq!(
            parse_reset_spec("Jan 2, 1:00am (UTC)", late_dec),
            Some(utc(2099, 1, 2, 1, 0))
        );
        // July in New York is EDT (UTC-4).
        let jul = utc(2098, 7, 10, 12, 0);
        assert_eq!(
            parse_reset_spec("Jul 12, 10am (America/New_York)", jul),
            Some(utc(2098, 7, 12, 14, 0))
        );
        // Spring-forward eve: 11:59pm EST is 29 minutes ahead, not a day.
        let spring_eve = utc(2026, 3, 8, 4, 30);
        assert_eq!(
            parse_reset_spec("11:59pm (America/New_York)", spring_eve),
            Some(utc(2026, 3, 8, 4, 59))
        );
        // Summer in Berlin is CEST (UTC+2), winter CET.
        assert_eq!(
            parse_reset_spec("Jul 1, 12pm (Europe/Berlin)", jul),
            Some(utc(2098, 7, 1, 10, 0))
        );
        assert_eq!(
            parse_reset_spec("Jan 1, 12pm (Europe/Berlin)", late_dec),
            Some(utc(2099, 1, 1, 11, 0))
        );
    }
}
