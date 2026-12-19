//! `claude-usage-v1`: the `/usage` screen (ported from the legacy
//! `claude_usage.rs` text parser, now over a rendered [`Screen`]).
//!
//! ```text
//!  Current session
//!  █████████▌                         19% used
//!  Resets 3:59pm (America/New_York)
//!
//!  Current week (all models)
//!  ███                                 6% used
//!  Resets Nov 20, 2:59pm (America/New_York)
//!
//!  Current week (Sonnet only)
//!  ...
//! ```
//!
//! Windows are named `session` (5 hours), `weekly` (all models) and
//! `weekly-<model>` (one model's week). Sections after the windows (extra
//! usage, credits, spend) are not windows and are skipped.
use super::reset::parse_reset_spec;
use aswap_core::{Screen, ScreenRead, Usage, Window, usage::WEEK_MINUTES};

/// The id the manifest's `usage.parser` names.
pub(super) const ID: &str = "claude-usage-v1";

const SESSION_MINUTES: u64 = 300;

/// The screen while the usage panel is still loading.
const LOADING: &str = "loading usage";

/// Reads a usage screen at `now`; `login_required` says whether the
/// manifest's login patterns are on it.
pub(super) fn read_usage(screen: &Screen, now: u64, login_required: bool) -> ScreenRead {
    if login_required {
        return ScreenRead::LoginRequired;
    }
    let parsed = parse(screen.lines(), now);
    if parsed.pending || screen.text().to_ascii_lowercase().contains(LOADING) {
        return ScreenRead::NotYet;
    }
    if parsed.windows.is_empty() {
        return ScreenRead::Unrecognized;
    }
    let usage = Usage {
        windows: parsed.windows,
        ..Default::default()
    };
    match usage.check() {
        Ok(()) => ScreenRead::Usage(usage),
        Err(_) => ScreenRead::Unrecognized,
    }
}

struct Parsed {
    windows: Vec<Window>,
    /// A window header whose percentage is not drawn yet.
    pending: bool,
}

struct Pending {
    name: String,
    duration_minutes: u64,
    used_percent: Option<f64>,
    resets_at: Option<u64>,
}

fn parse<'a>(lines: impl Iterator<Item = &'a str>, now: u64) -> Parsed {
    let mut parsed = Parsed {
        windows: Vec::new(),
        pending: false,
    };
    let mut current: Option<Pending> = None;
    let flush = |pending: &mut Option<Pending>, parsed: &mut Parsed| {
        let Some(p) = pending.take() else { return };
        match p.used_percent {
            None => parsed.pending = true,
            Some(used_percent) if parsed.windows.iter().all(|w| w.name != p.name) => {
                parsed.windows.push(Window {
                    name: p.name,
                    used_percent,
                    resets_at: p.resets_at,
                    duration_minutes: Some(p.duration_minutes),
                });
            }
            Some(_) => {}
        }
    };
    for raw in lines {
        let line = unframe(raw);
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if is_ignored_section_header(&lower) {
            flush(&mut current, &mut parsed);
            continue;
        }
        if let Some((name, duration_minutes, rest)) = parse_window_header(line) {
            flush(&mut current, &mut parsed);
            let mut pending = Pending {
                name,
                duration_minutes,
                used_percent: None,
                resets_at: None,
            };
            if let Some(rest) = rest {
                pending.used_percent = extract_used_percent(rest);
                pending.resets_at = extract_reset_from_line(rest, now);
            }
            current = Some(pending);
            continue;
        }
        if let Some(pending) = current.as_mut() {
            if pending.used_percent.is_none() {
                pending.used_percent = extract_used_percent(line);
            }
            if pending.resets_at.is_none() {
                pending.resets_at = extract_reset_from_line(line, now);
            }
        }
    }
    flush(&mut current, &mut parsed);
    parsed
}

/// A row without the box border or tree mark around it.
fn unframe(row: &str) -> &str {
    row.trim_matches(|c: char| {
        c.is_whitespace() || c == '\u{23bf}' || ('\u{2500}'..='\u{257f}').contains(&c)
    })
}

fn is_ignored_section_header(lower: &str) -> bool {
    lower.starts_with("extra usage")
        || lower.starts_with("usage credits")
        || lower.starts_with("spend limit")
        || lower.starts_with("spend (utc)")
        || lower.starts_with("claude code and cowork credit")
        || lower.starts_with("what's contributing to your usage")
        || lower.starts_with("estimated cost:")
        || lower == "credit"
}

/// A window header (`Header` alone, or `Header: rest`): its window name,
/// duration and the rest of the line.
fn parse_window_header(line: &str) -> Option<(String, u64, Option<&str>)> {
    let (head, rest) = match line.find(':') {
        Some(idx) => (line[..idx].trim(), Some(line[idx + 1..].trim())),
        None => (line.trim(), None),
    };
    let lower = head.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "current session" | "session (5h)" | "5-hour session" | "5h session"
    ) {
        return Some(("session".to_owned(), SESSION_MINUTES, rest));
    }
    if matches!(
        lower.as_str(),
        "current week (all models)" | "current week" | "weekly (all models)" | "current week (all)"
    ) {
        return Some(("weekly".to_owned(), WEEK_MINUTES, rest));
    }
    for prefix in ["current week (", "weekly ("] {
        if let Some(inner) = lower.strip_prefix(prefix).and_then(|s| s.strip_suffix(')')) {
            let inner = inner.trim();
            if inner == "all models" || inner == "all" {
                return Some(("weekly".to_owned(), WEEK_MINUTES, rest));
            }
            if let Some(slug) = model_slug(inner) {
                return Some((format!("weekly-{slug}"), WEEK_MINUTES, rest));
            }
        }
    }
    None
}

/// A model label (`Sonnet only`, `Opus`) as a window-name part (`sonnet`,
/// `opus`): lowercase ASCII letters and digits joined by `-`, at most 32.
fn model_slug(raw: &str) -> Option<String> {
    let mut s = raw.trim().to_ascii_lowercase();
    if let Some(stripped) = s.strip_suffix(" only") {
        s = stripped.trim().to_owned();
    }
    if s.is_empty() || s == "all" || s == "all models" {
        return None;
    }
    let mut slug = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-').to_owned();
    (!slug.is_empty() && slug.len() <= 32).then_some(slug)
}

/// `42% used`, or `58% left` / `58% remaining` as 42 used.
fn extract_used_percent(text: &str) -> Option<f64> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find('%') {
        let pct_idx = pos + rel;
        // Back over digits and at most one decimal point.
        let mut num_start = pct_idx;
        let mut saw_dot = false;
        while num_start > 0 {
            let b = bytes[num_start - 1];
            if b.is_ascii_digit() {
                num_start -= 1;
            } else if b == b'.' && !saw_dot {
                saw_dot = true;
                num_start -= 1;
            } else {
                break;
            }
        }
        if num_start < pct_idx {
            let negative = num_start > 0 && bytes[num_start - 1] == b'-';
            let after = lower[pct_idx + 1..].trim_start();
            if !negative
                && let Ok(val) = lower[num_start..pct_idx].parse::<f64>()
                && val.is_finite()
                && (0.0..=100.0).contains(&val)
            {
                if after.starts_with("used") {
                    return Some(val);
                }
                if after.starts_with("left") || after.starts_with("remaining") {
                    return Some((100.0 - val).clamp(0.0, 100.0));
                }
            }
        }
        pos = pct_idx + 1;
    }
    None
}

fn extract_reset_from_line(line: &str, now: u64) -> Option<u64> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.find("resets ")?;
    let after = line[idx + "resets ".len()..].trim();
    let spec = after.split('·').next().unwrap_or(after).trim();
    parse_reset_spec(spec, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(lines: &[&str], now: u64) -> ScreenRead {
        read_usage(&Screen::new(100, 30, lines), now, false)
    }

    #[test]
    fn single_line_and_multi_line_windows() {
        let now = 4_070_908_800;
        let ScreenRead::Usage(u) = read(
            &[
                "Current session: 42% used · resets in 2h 15m",
                "Current week (all models): 80% used",
            ],
            now,
        ) else {
            panic!("not read")
        };
        assert_eq!(u.windows.len(), 2);
        assert_eq!(u.windows[0].name, "session");
        assert_eq!(u.windows[0].duration_minutes, Some(300));
        assert_eq!(u.windows[0].resets_at, Some(now + 2 * 3600 + 15 * 60));
        assert_eq!(u.windows[1].name, "weekly");
        assert_eq!(u.windows[1].used_percent, 80.0);
    }

    #[test]
    fn model_weeks_left_percentages_and_skipped_sections() {
        let ScreenRead::Usage(u) = read(
            &[
                "│ Current week (Sonnet only) │",
                "│ ███        25% left        │",
                "Weekly (Opus 4)",
                "10.5% used",
                "Extra usage",
                "$12.00 spent 50% used",
                "Current week (all)",
                "-5% used 7% used",
            ],
            0,
        ) else {
            panic!("not read")
        };
        let names: Vec<_> = u.windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["weekly-sonnet", "weekly-opus-4", "weekly"]);
        assert_eq!(u.windows[0].used_percent, 75.0);
        assert_eq!(u.windows[1].used_percent, 10.5);
        assert_eq!(u.windows[2].used_percent, 7.0);
    }

    #[test]
    fn a_header_without_its_percentage_is_not_yet_drawn() {
        assert_eq!(
            read(
                &["Current session", "19% used", "Current week (all models)"],
                0
            ),
            ScreenRead::NotYet
        );
        assert_eq!(read(&["Loading usage…"], 0), ScreenRead::NotYet);
        assert_eq!(read(&["Welcome", "> "], 0), ScreenRead::Unrecognized);
        assert_eq!(
            read_usage(&Screen::new(10, 2, ["x"]), 0, true),
            ScreenRead::LoginRequired
        );
    }

    #[test]
    fn slugs_are_safe_names() {
        assert_eq!(model_slug("Sonnet only").as_deref(), Some("sonnet"));
        assert_eq!(model_slug(" Opus 4.5 ").as_deref(), Some("opus-4-5"));
        assert_eq!(model_slug("all models"), None);
        assert_eq!(model_slug("…"), None);
        assert_eq!(model_slug(&"x".repeat(33)), None);
    }
}
