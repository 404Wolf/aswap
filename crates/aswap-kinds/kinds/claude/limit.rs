//! `claude-limit-v1`: what a run's screen shows (ported from the legacy
//! `terminal.rs` diagnostic rules, now over a rendered [`Screen`]).
//!
//! Only the CLI's own diagnostics count, at the start of a row (after a
//! box border or the `⎿` tree mark), never prose that quotes them: a
//! limit notice ("You've hit your weekly limit · resets …", API 429
//! errors), a compaction that failed on the weekly limit, the limit menu
//! ("What do you want to do?" with "1. Stop and wait for limit to reset"),
//! an expired or revoked login, and a rejected model. A diagnostic the TUI
//! wrapped over the next rows is read joined. Whether an event is new
//! (not a redraw) and whether screen-only evidence is corroborated is the
//! supervisor's call.
use aswap_core::{LimitSource, RunEvent, Screen};

/// The id the manifest's `run.limit_screen` names.
pub(super) const ID: &str = "claude-limit-v1";

/// How many following rows a wrapped diagnostic may continue on.
const WRAP_ROWS: usize = 2;

/// The limit menu's header row.
const MENU_HEADER: &str = "what do you want to do?";

/// Another CLI's usage-limit wording; on this kind's screen it is tool
/// output, never this account's notice.
const FOREIGN_LIMIT: &str = "you've hit your usage limit";

/// The diagnostics on one screen.
#[derive(Default)]
struct Found {
    notice: bool,
    compaction: bool,
    menu: bool,
    login: bool,
    model: bool,
}

/// Classifies a run's screen; `idle` says whether the manifest's idle
/// prompt is on it. Events come in a fixed order: limits (notice,
/// compaction, menu), expired login, rejected model, idle.
pub(super) fn classify(screen: &Screen, idle: bool) -> Vec<RunEvent> {
    let rows: Vec<String> = screen.lines().map(normalize).collect();
    let mut found = Found::default();
    // Rows that continued a diagnostic read joined are never a diagnostic
    // of their own (a wrapped compaction failure's second row starts like
    // a plain notice). A diagnostic is joined with following rows only
    // until it matches.
    let mut continued = 0;
    for (i, row) in rows.iter().enumerate() {
        if row.is_empty() || i < continued {
            continue;
        }
        let mut joined = String::new();
        for (k, next) in rows[i..].iter().take(WRAP_ROWS + 1).enumerate() {
            if next.is_empty() {
                break;
            }
            if !joined.is_empty() {
                joined.push(' ');
            }
            joined.push_str(next);
            let (limit, login, model) = diagnostic_line(&joined);
            let compaction = compaction_limit(&joined);
            found.notice |= limit;
            found.login |= login;
            found.model |= model;
            found.compaction |= compaction;
            if limit || login || model || compaction {
                // The diagnostic is complete: rows after it are their own.
                continued = i + k + 1;
                break;
            }
        }
        let option = match row.strip_prefix(MENU_HEADER) {
            Some(rest) if !rest.trim().is_empty() => Some(rest),
            Some(_) => rows[i + 1..]
                .iter()
                .find(|r| !r.is_empty())
                .map(String::as_str),
            None => None,
        };
        found.menu |= option.is_some_and(limit_option);
    }
    let mut events = Vec::new();
    for (on, source) in [
        (found.notice, LimitSource::Notice),
        (found.compaction, LimitSource::Compaction),
        (found.menu, LimitSource::Menu),
    ] {
        if on {
            events.push(RunEvent::limit(source));
        }
    }
    if found.login {
        events.push(RunEvent::LoginExpired);
    }
    if found.model {
        events.push(RunEvent::ModelRejected);
    }
    if idle {
        events.push(RunEvent::Idle);
    }
    events
}

/// A row lowercased, curly apostrophes straightened, and the box border,
/// tree mark and blanks around it removed.
pub(super) fn normalize(row: &str) -> String {
    let decoded = row.to_lowercase().replace(['\u{2019}', '\u{2018}'], "'");
    let frame =
        |c: char| c.is_whitespace() || c == '\u{23bf}' || ('\u{2500}'..='\u{257f}').contains(&c);
    decoded.trim_matches(frame).to_owned()
}

/// One normalized row: (usage limit, login failure, rejected model).
fn diagnostic_line(line: &str) -> (bool, bool, bool) {
    let api = line
        .strip_prefix("api error:")
        .or_else(|| line.strip_prefix("error:"));
    let notice = !line.starts_with(FOREIGN_LIMIT) && hit_limit_notice(line);
    let standalone = matches!(line, "usage_limit_reached" | "rate_limit_exceeded")
        || (line.starts_with("the ") && unsupported_model_message(line))
        || line.starts_with("oauth token revoked \u{b7} please run /login")
        || line.starts_with("login expired \u{b7} please run /login")
        || notice
        || line.starts_with("you're out of extra usage");
    let Some(text) = api.or(standalone.then_some(line)) else {
        return (false, false, false);
    };
    (
        limit_message(text)
            || text.trim_start().starts_with("429 ")
            || notice
            || line.contains("out of extra usage"),
        auth_message(text) || text.trim_start().starts_with("401 "),
        unsupported_model_message(text),
    )
}

/// A compaction that failed on the weekly limit (normalized row).
pub(super) fn compaction_limit(line: &str) -> bool {
    let Some(notice) = line.strip_prefix("prompt is too long · automatic compaction failed: ")
    else {
        return false;
    };
    notice == "you've hit your weekly limit"
        || notice
            .strip_prefix("you've hit your weekly limit · resets ")
            .is_some_and(|reset| !reset.is_empty())
}

/// The limit menu's first option.
fn limit_option(text: &str) -> bool {
    let option = text.trim_start().trim_start_matches('❯').trim_start();
    let Some(rest) = option.strip_prefix("1. stop and wait for limit to reset") else {
        return false;
    };
    matches!(rest.trim(), "" | "2. upgrade")
}

/// The usage-limit notice in every wording the CLI has used: "You've hit
/// your limit", "… your session limit", "… your 5-hour limit", "… your
/// weekly limit", and model limits ("… your Opus limit", "… your Fable
/// weekly limit"), each optionally followed by " · resets …". Only at the
/// start of the (normalized) row.
fn hit_limit_notice(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("you've hit your ") else {
        return false;
    };
    let head = rest.split('\u{b7}').next().unwrap_or("").trim();
    let words: Vec<_> = head.split_whitespace().collect();
    !words.is_empty()
        && words.len() <= 4
        && words
            .last()
            .is_some_and(|w| w.trim_end_matches(|c: char| c.is_ascii_punctuation()) == "limit")
}

fn limit_message(text: &str) -> bool {
    let text = text.to_lowercase().replace(['\u{2019}', '\u{2018}'], "'");
    [
        "http 429",
        "status 429",
        "429 too many requests",
        "usage_limit_reached",
        "rate_limit_exceeded",
        "rate limit reached",
        "usage limit reached",
    ]
    .iter()
    .any(|needle| text.contains(needle))
        || text
            .match_indices("you've hit your ")
            .any(|(at, _)| hit_limit_notice(&text[at..]))
}

/// Explicit authentication failures; a bare 401 in prose does not match.
fn auth_message(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "login expired",
        "oauth token revoked",
        "token has expired",
        "token is expired",
        "authentication token expired",
        "invalid authentication token",
        "refresh_token_reused",
        "refresh token has expired",
        "http 401",
        "status 401",
        "401 unauthorized",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// The provider rejected the model, rather than this account's quota.
fn unsupported_model_message(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("model_not_found") || text.contains("does not have access to model")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(lines: &[&str]) -> Vec<RunEvent> {
        classify(&Screen::new(120, 30, lines), false)
    }
    const NOTICE: RunEvent = RunEvent::Limit {
        source: LimitSource::Notice,
        id: None,
    };
    const COMPACTION: RunEvent = RunEvent::Limit {
        source: LimitSource::Compaction,
        id: None,
    };
    const MENU: RunEvent = RunEvent::Limit {
        source: LimitSource::Menu,
        id: None,
    };

    /// Every wording the CLI has printed for a usage limit, plain, in its
    /// tree mark and in its bordered dialog (curly apostrophe too).
    #[test]
    fn every_limit_notice_is_recognized() {
        for notice in [
            "You've hit your weekly limit · resets Nov 20, 3am (America/New_York)",
            "You've hit your session limit · resets 4am (America/New_York)",
            "You've hit your 5-hour limit · resets 8:30pm (America/New_York)",
            "You've hit your limit · resets tomorrow",
            "You've hit your Fable limit",
            "You've hit your Opus weekly limit · resets Nov 21, 9pm",
            "You\u{2019}ve hit your weekly limit · resets Nov 20, 3am",
            "API Error: 429 {\"type\":\"rate_limit_error\"}",
            "Error: rate limit reached",
            "usage_limit_reached",
            "You're out of extra usage · resets Dec 1",
        ] {
            for row in [
                format!("  \u{23bf}  {notice}"),
                notice.to_owned(),
                format!("\u{2502} {notice}   \u{2502}"),
            ] {
                assert_eq!(events(&[row.as_str()]), [NOTICE], "{row}");
            }
        }
    }

    #[test]
    fn prose_quotes_and_other_wordings_are_not_diagnostics() {
        for prose in [
            "\u{25cf} You've hit your weekly limit, so I stopped here.",
            "\u{276f} why did you've hit your weekly limit show up?",
            "  - you've hit your weekly limit when the account is at 100%",
            "You've hit your stride, and the session limit is far away",
            "You've hit your usage limit. Try again at 4:31 PM.",
            "\u{25cf} Discuss API Error: 429 usage_limit_reached and token has expired.",
            "\u{276f} What do you want to do? 1. Stop and wait for limit to reset",
            "processed 429 items, 401 files",
            "5-hour limit: 90% used",
            "\u{25cf} Prompt is too long · automatic compaction failed: You've hit your weekly limit",
        ] {
            assert_eq!(events(&[prose]), [], "{prose}");
        }
    }

    #[test]
    fn a_wrapped_notice_is_read_joined() {
        assert_eq!(
            events(&[
                "  \u{23bf}  You've hit your",
                "     weekly limit · resets Nov 20, 3am"
            ]),
            [NOTICE]
        );
        // A blank row ends the diagnostic.
        assert_eq!(events(&["You've hit your", "", "weekly limit"]), []);
    }

    #[test]
    fn compaction_and_menu_are_distinct_from_a_plain_notice() {
        assert_eq!(
            events(&[
                "\u{23bf} Prompt is too long · automatic compaction failed: You\u{2019}ve hit your weekly limit · resets Nov 22, 9am (America/New_York) · /clear to start fresh"
            ]),
            [COMPACTION]
        );
        assert_eq!(
            events(&[
                "\u{23bf} Prompt is too long · automatic compaction failed:",
                "  You've hit your weekly limit"
            ]),
            [COMPACTION]
        );
        assert_eq!(
            events(&[
                "\u{2502} What do you want to do?               \u{2502}",
                "\u{2502}                                       \u{2502}",
                "\u{2502} \u{276f} 1. Stop and wait for limit to reset \u{2502}",
                "\u{2502}   2. Upgrade your plan                \u{2502}",
            ]),
            [MENU]
        );
        assert_eq!(
            events(&["What do you want to do?  1. Stop and wait for limit to reset  2. Upgrade"]),
            [MENU]
        );
        assert_eq!(events(&["1. Stop and wait for limit to reset"]), []);
        assert_eq!(
            events(&["What do you want to do?", "1. Something else"]),
            []
        );
    }

    #[test]
    fn login_and_model_failures() {
        for row in [
            "Login expired · Please run /login",
            "OAuth token revoked · Please run /login",
            "API Error: 401 {\"type\":\"authentication_error\"}",
            "Error: invalid authentication token",
        ] {
            assert_eq!(events(&[row]), [RunEvent::LoginExpired], "{row}");
        }
        for row in [
            "API Error: 404 model_not_found",
            "The organization does not have access to model synthetic-1",
        ] {
            assert_eq!(events(&[row]), [RunEvent::ModelRejected], "{row}");
        }
        assert_eq!(events(&["login successful"]), []);
    }

    #[test]
    fn a_complete_diagnostic_is_not_joined_with_the_next_row() {
        assert_eq!(
            events(&["Login expired · Please run /login", "429 too many requests"]),
            [RunEvent::LoginExpired]
        );
        assert_eq!(
            events(&[
                "Login expired · Please run /login",
                "You've hit your weekly limit"
            ]),
            [NOTICE, RunEvent::LoginExpired]
        );
    }

    #[test]
    fn events_keep_a_fixed_order_and_appear_once() {
        let screen = Screen::new(
            80,
            6,
            [
                "> ",
                "Login expired · Please run /login",
                "You've hit your weekly limit",
                "You've hit your session limit",
            ],
        );
        assert_eq!(
            classify(&screen, true),
            [NOTICE, RunEvent::LoginExpired, RunEvent::Idle]
        );
    }
}
