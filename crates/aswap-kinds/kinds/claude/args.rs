//! Launch arguments: what a resume keeps, and what a launch asks of its
//! account (ported from the legacy `session.rs`, `AutoArgs`).
//!
//! A resume keeps every option a run set (with its values) and drops what
//! was said once: the session choice (`--resume`, `--session-id`,
//! `--continue`, `--fork-session`), print mode and the prompt (positional
//! words, or anything after `--`). An option whose arity is unknown and
//! that is followed by a word makes the replay ambiguous (the word may be
//! its value or the prompt): such a run is not resumed automatically.
use aswap_core::{KindError, LaunchConstraints, SessionId};
use std::ffi::{OsStr, OsString};

/// Options that choose the session: dropped, with their value.
const SESSION_WITH_VALUE: [&str; 3] = ["--resume", "-r", "--session-id"];
/// Options that choose the session: dropped.
const SESSION_FLAGS: [&str; 3] = ["--continue", "-c", "--fork-session"];
/// Print mode: said once.
const ONE_SHOT: [&str; 2] = ["--print", "-p"];

/// Options without a value.
const BOOLEAN: [&str; 15] = [
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
    "--verbose",
    "--no-chrome",
    "--chrome",
    "--disable-slash-commands",
    "--bare",
    "--worktree",
    "--ide",
    "--strict-mcp-config",
    "--json",
    "--help",
    "-h",
    "--version",
    "-v",
];
/// Options with exactly one value.
const SINGLE: [&str; 19] = [
    "--model",
    "--permission-mode",
    "--effort",
    "--settings",
    "--setting-sources",
    "--system-prompt",
    "--system-prompt-file",
    "--append-system-prompt",
    "--append-system-prompt-file",
    "--agent",
    "--agents",
    "--fallback-model",
    "--input-format",
    "--output-format",
    "--max-budget-usd",
    "--max-turns",
    "--debug-file",
    "--json-schema",
    "--remote",
];
/// Options taking every following word.
const VARIADIC: [&str; 8] = [
    "--add-dir",
    "--mcp-config",
    "--tools",
    "--allowedTools",
    "--allowed-tools",
    "--disallowedTools",
    "--disallowed-tools",
    "--plugin-dir",
];

/// A session id the CLI resumes: a lowercase or uppercase hex UUID.
fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn is_option(arg: &OsStr) -> bool {
    arg.to_str().is_some_and(|a| a.starts_with('-') && a != "-")
}

/// The arguments that resume `session` after a run launched with
/// `original`: `--resume <session>` and every option `original` kept.
pub(super) fn resume_args(
    session: &SessionId,
    original: &[OsString],
) -> Result<Vec<OsString>, KindError> {
    if !uuid(session.as_str()) {
        return Err(KindError::Session);
    }
    let mut args: Vec<OsString> = vec!["--resume".into(), session.as_str().into()];
    let mut i = 0;
    while i < original.len() {
        let arg = &original[i];
        let Some(text) = arg.to_str().filter(|_| is_option(arg)) else {
            // A positional word (or one that is not text): the prompt.
            i += 1;
            continue;
        };
        if text == "--" {
            break;
        }
        let (key, inline) = text
            .split_once('=')
            .map_or((text, false), |(key, _)| (key, true));
        let next_word = |at: usize| original.get(at).filter(|a| !is_option(a));
        if SESSION_WITH_VALUE.contains(&key) {
            if !inline && next_word(i + 1).is_some() {
                i += 1;
            }
        } else if SESSION_FLAGS.contains(&key) || ONE_SHOT.contains(&key) {
            // Said once: dropped.
        } else {
            args.push(arg.clone());
            if !inline && !BOOLEAN.contains(&key) {
                if SINGLE.contains(&key) {
                    if let Some(value) = original.get(i + 1) {
                        args.push(value.clone());
                        i += 1;
                    }
                } else {
                    if !VARIADIC.contains(&key) && next_word(i + 1).is_some() {
                        return Err(KindError::AmbiguousArgs);
                    }
                    while let Some(value) = next_word(i + 1) {
                        args.push(value.clone());
                        i += 1;
                    }
                }
            }
        }
        i += 1;
    }
    Ok(args)
}

/// What a launch asks of its account: the model it names, if any.
pub(super) fn launch_constraints(args: &[OsString]) -> LaunchConstraints {
    let mut model = None;
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        let text = arg.to_str().unwrap_or("");
        if text == "--" {
            break;
        }
        if let Some(value) = text.strip_prefix("--model=") {
            model = Some(value.to_owned());
        } else if text == "--model" {
            model = args.get(i + 1).and_then(|v| v.to_str()).map(str::to_owned);
            i += 1;
        }
        i += 1;
    }
    LaunchConstraints {
        model: model.filter(|m| !m.is_empty()),
        family: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0b6f1c3e-1111-4222-8333-944455556666";
    const OTHER: &str = "1b6f1c3e-1111-4222-8333-944455556666";

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }
    fn resume(args: &[&str]) -> Result<Vec<OsString>, KindError> {
        resume_args(&SessionId::new(ID).unwrap(), &os(args))
    }

    #[test]
    fn options_are_kept_and_once_only_input_dropped() {
        assert_eq!(
            resume(&[
                "--session-id",
                OTHER,
                "--model",
                "opus",
                "--verbose",
                "--add-dir",
                "/a",
                "/b",
                "--permission-mode=plan",
                "fix the bug",
                "--",
                "--model",
                "x",
            ])
            .unwrap(),
            os(&[
                "--resume",
                ID,
                "--model",
                "opus",
                "--verbose",
                "--add-dir",
                "/a",
                "/b",
                "--permission-mode=plan",
            ])
        );
        assert_eq!(
            resume(&["-r", OTHER, "-c", "--fork-session", "-p", "hello"]).unwrap(),
            os(&["--resume", ID])
        );
        assert_eq!(
            resume(&["--resume=x", "--dangerously-skip-permissions"]).unwrap(),
            os(&["--resume", ID, "--dangerously-skip-permissions"])
        );
        // An unknown option at the end, or before another option, has no
        // value to misread.
        assert_eq!(
            resume(&["--new-flag", "--verbose", "--other"]).unwrap(),
            os(&["--resume", ID, "--new-flag", "--verbose", "--other"])
        );
    }

    #[test]
    fn an_unknown_option_before_a_word_is_ambiguous() {
        assert_eq!(
            resume(&["--new-flag", "word"]),
            Err(KindError::AmbiguousArgs)
        );
        assert!(resume(&["--new-flag=value", "word"]).is_ok());
    }

    #[test]
    fn only_a_uuid_session_is_resumed() {
        let args = os(&[]);
        for bad in ["conv_1", "0b6f1c3e11114222833394445555666612345"] {
            assert_eq!(
                resume_args(&SessionId::new(bad).unwrap(), &args),
                Err(KindError::Session)
            );
        }
        assert!(resume_args(&SessionId::new(ID.to_uppercase()).unwrap(), &args).is_ok());
    }

    #[test]
    fn the_model_is_the_launch_constraint() {
        assert_eq!(
            launch_constraints(&os(&["--model", "sonnet"]))
                .model
                .as_deref(),
            Some("sonnet")
        );
        assert_eq!(
            launch_constraints(&os(&["--model=opus", "x"]))
                .model
                .as_deref(),
            Some("opus")
        );
        assert_eq!(
            launch_constraints(&os(&["--", "--model", "opus"])),
            LaunchConstraints::default()
        );
        assert_eq!(
            launch_constraints(&os(&["--model="])),
            LaunchConstraints::default()
        );
    }
}
