//! Manifest checks beyond what the types enforce.
use super::{Action, Lifecycle, Manifest, ManifestError, Step};

type Checked = Result<(), ManifestError>;

fn invalid(field: impl Into<String>, problem: &'static str) -> ManifestError {
    ManifestError::Invalid {
        field: field.into(),
        problem,
    }
}
fn check(ok: bool, field: impl Into<String>, problem: &'static str) -> Checked {
    if ok {
        Ok(())
    } else {
        Err(invalid(field, problem))
    }
}

/// An environment variable name: `[A-Z_][A-Z0-9_]*`.
fn env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}
/// A name for code behind a trait: `[a-z0-9][a-z0-9-]*`, at most 64 bytes.
fn impl_name(name: &str) -> bool {
    name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
/// A path inside the home: relative, no `..`, no empty or `.` parts.
fn home_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains('\0')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}
/// A non-empty JSON pointer (RFC 6901): starts with `/`, `~` only as
/// `~0`/`~1`. (The empty whole-document pointer is not useful here.)
fn json_pointer(pointer: &str) -> bool {
    pointer.starts_with('/') && {
        let bytes = pointer.as_bytes();
        bytes
            .iter()
            .enumerate()
            .all(|(i, b)| *b != b'~' || matches!(bytes.get(i + 1), Some(b'0' | b'1')))
    }
}
/// The `{placeholders}` in a template, all of which must be in `allowed`,
/// and braces must pair up.
fn placeholders(template: &str, allowed: &[&str]) -> Option<Vec<String>> {
    let mut found = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find(['{', '}']) {
        if rest[open..].starts_with('}') {
            return None;
        }
        let after = &rest[open + 1..];
        let close = after.find('}')?;
        let name = &after[..close];
        if !allowed.contains(&name) {
            return None;
        }
        found.push(name.to_owned());
        rest = &after[close + 1..];
    }
    Some(found)
}
fn template(field: &str, value: &str, allowed: &[&str]) -> Result<Vec<String>, ManifestError> {
    placeholders(value, allowed).ok_or_else(|| invalid(field, "unknown placeholder or stray brace"))
}
/// A version requirement: comma-separated `op x[.y[.z]]` with op one of
/// `>=`, `>`, `<=`, `<`, `=`.
fn versions(req: &str) -> bool {
    !req.trim().is_empty()
        && req.split(',').all(|part| {
            let part = part.trim();
            let version = [">=", "<=", ">", "<", "="]
                .iter()
                .find_map(|op| part.strip_prefix(op))
                .map(str::trim);
            version.is_some_and(|v| {
                let parts: Vec<&str> = v.split('.').collect();
                (1..=3).contains(&parts.len())
                    && parts.iter().all(|p| {
                        !p.is_empty() && p.len() <= 9 && p.bytes().all(|b| b.is_ascii_digit())
                    })
            })
        })
}
fn steps(field: &str, steps: &[Step]) -> Checked {
    check(!steps.is_empty(), field, "no steps")?;
    for (i, step) in steps.iter().enumerate() {
        match step {
            Step::Type(text) => check(
                !text.is_empty() && !text.chars().any(char::is_control),
                format!("{field}[{i}]"),
                "typed text must be non-empty and free of control characters",
            )?,
            Step::Wait { timeout_s, .. } => check(
                (1..=600).contains(timeout_s),
                format!("{field}[{i}].timeout_s"),
                "must be 1 to 600",
            )?,
            Step::Key(_) => {}
        }
    }
    check(
        steps.iter().any(|s| matches!(s, Step::Wait { .. })),
        field,
        "needs a wait step",
    )
}
fn action(field: &str, action: &Action, needs_window: bool) -> Checked {
    steps(&format!("{field}.steps"), &action.steps)?;
    if let Some(parser) = &action.parser {
        check(
            impl_name(parser),
            format!("{field}.parser"),
            "not an implementation name",
        )?;
    }
    match &action.window {
        Some(window) => check(
            !window.trim().is_empty(),
            format!("{field}.window"),
            "empty",
        ),
        None => check(!needs_window, format!("{field}.window"), "required"),
    }
}

pub(super) fn manifest(m: &Manifest) -> Checked {
    let kind = &m.kind;
    check(
        !kind.binary.is_empty()
            && !kind.binary.contains(['/', '\0'])
            && !kind.binary.contains(char::is_whitespace),
        "kind.binary",
        "must be a bare executable name",
    )?;
    check(
        env_name(&kind.binary_env),
        "kind.binary_env",
        "not an environment variable name",
    )?;
    for (i, name) in kind.env_remove.iter().enumerate() {
        check(
            env_name(name),
            format!("kind.env_remove[{i}]"),
            "not an environment variable name",
        )?;
    }
    check(
        versions(&kind.versions),
        "kind.versions",
        "not a version requirement",
    )?;

    let home = &m.home;
    match (&home.env, &home.flag) {
        (Some(env), None) => check(
            env_name(env),
            "home.env",
            "not an environment variable name",
        )?,
        (None, Some(flag)) => {
            let found = template("home.flag", flag, &["home"])?;
            check(
                found == ["home"] && flag.starts_with('-'),
                "home.flag",
                "must be a flag containing {home} once",
            )?;
        }
        _ => return Err(invalid("home", "exactly one of env or flag")),
    }
    check(!home.credentials.is_empty(), "home.credentials", "empty")?;
    for (i, path) in home.credentials.iter().enumerate() {
        check(
            home_path(path),
            format!("home.credentials[{i}]"),
            "not a path inside the home",
        )?;
    }
    if let Some(config) = &home.account_config {
        check(
            home_path(&config.file),
            "home.account_config.file",
            "not a path inside the home",
        )?;
        check(
            config
                .private_keys
                .iter()
                .chain(&config.private_prefixes)
                .all(|k| !k.is_empty()),
            "home.account_config",
            "empty key",
        )?;
    }
    for (i, seed) in home.seed.iter().enumerate() {
        check(
            home_path(&seed.file),
            format!("home.seed[{i}].file"),
            "not a path inside the home",
        )?;
        check(
            !home.credentials.contains(&seed.file),
            format!("home.seed[{i}].file"),
            "may not be a credentials file",
        )?;
    }

    let creds = &m.credentials;
    check(
        impl_name(&creds.access_only),
        "credentials.access_only",
        "not an implementation name",
    )?;
    check(
        json_pointer(&creds.expiry.pointer),
        "credentials.expiry.pointer",
        "not a JSON pointer",
    )?;
    check(!creds.identity.is_empty(), "credentials.identity", "empty")?;
    for (i, pointer) in creds.identity.iter().enumerate() {
        check(
            json_pointer(pointer),
            format!("credentials.identity[{i}]"),
            "not a JSON pointer",
        )?;
    }
    check(
        creds.refresh_lead_s <= 3600,
        "credentials.refresh_lead_s",
        "over 3600",
    )?;

    let h = &m.harness;
    check(
        impl_name(&h.kind),
        "harness.kind",
        "not an implementation name",
    )?;
    for (name, value) in &h.env {
        check(
            env_name(name),
            format!("harness.env.{name}"),
            "not an environment variable name",
        )?;
        template(&format!("harness.env.{name}"), value, &["home"])?;
    }
    let [cols, rows] = h.size;
    check(
        (40..=500).contains(&cols),
        "harness.size",
        "columns must be 40 to 500",
    )?;
    check(
        (10..=200).contains(&rows),
        "harness.size",
        "rows must be 10 to 200",
    )?;
    match (h.lifecycle, h.recycle_after_s) {
        (Lifecycle::Persistent, Some(s)) => check(
            (600..=7 * 86_400).contains(&s),
            "harness.recycle_after_s",
            "must be 600 to 604800",
        )?,
        (Lifecycle::Persistent, None) => {
            return Err(invalid(
                "harness.recycle_after_s",
                "required for a persistent TUI",
            ));
        }
        (Lifecycle::PerPoll, Some(_)) => {
            return Err(invalid(
                "harness.recycle_after_s",
                "only for a persistent TUI",
            ));
        }
        (Lifecycle::PerPoll, None) => {}
    }
    check(!h.ready.any.is_empty(), "harness.ready.any", "empty")?;
    check(
        (1..=600).contains(&h.ready.timeout_s),
        "harness.ready.timeout_s",
        "must be 1 to 600",
    )?;
    check(
        !h.login_required.is_empty(),
        "harness.login_required",
        "empty",
    )?;
    for (i, dialog) in h.dialogs.iter().enumerate() {
        check(
            !dialog.keys.is_empty(),
            format!("harness.dialogs[{i}].keys"),
            "empty",
        )?;
    }

    let u = &m.usage;
    steps("usage.steps", &u.steps)?;
    check(
        impl_name(&u.parser),
        "usage.parser",
        "not an implementation name",
    )?;
    check(
        (60..=86_400).contains(&u.floor_s),
        "usage.floor_s",
        "must be 60 to 86400",
    )?;
    check(
        (u.floor_s..=86_400).contains(&u.interval_s),
        "usage.interval_s",
        "must be floor_s to 86400",
    )?;

    let r = &m.run;
    if !r.new_session.is_empty() {
        let found: Vec<String> = r
            .new_session
            .iter()
            .map(|a| template("run.new_session", a, &["session"]))
            .collect::<Result<Vec<_>, _>>()?
            .concat();
        check(
            found == ["session"],
            "run.new_session",
            "must use {session} once",
        )?;
    }
    let found: Vec<String> = r
        .resume
        .iter()
        .map(|a| template("run.resume", a, &["session"]))
        .collect::<Result<Vec<_>, _>>()?
        .concat();
    check(
        found == ["session"],
        "run.resume",
        "must use {session} once",
    )?;
    check(
        impl_name(&r.limit_screen),
        "run.limit_screen",
        "not an implementation name",
    )?;
    check(!r.idle.any.is_empty(), "run.idle.any", "empty")?;
    check(
        (1..=300).contains(&r.idle.quiet_s),
        "run.idle.quiet_s",
        "must be 1 to 300",
    )?;
    if let Some(transcripts) = &r.transcripts {
        let found = template("run.transcripts", transcripts, &["session"])?;
        check(
            found == ["session"] && home_path(transcripts),
            "run.transcripts",
            "must be a path inside the home using {session} once",
        )?;
    }
    check(
        r.switch_interval_s <= 3600,
        "run.switch_interval_s",
        "over 3600",
    )?;
    if let Some(early) = r.early_notice_s {
        check(
            (1..=300).contains(&early),
            "run.early_notice_s",
            "must be 1 to 300",
        )?;
    }
    for (i, arg) in r.refuse_args.iter().enumerate() {
        check(
            arg.starts_with('-') && arg.len() > 1,
            format!("run.refuse_args[{i}]"),
            "not a flag",
        )?;
    }

    if let Some(redeem) = &m.actions.redeem_reset {
        action("actions.redeem_reset", redeem, false)?;
    }
    if let Some(keeper) = &m.actions.keeper {
        action("actions.keeper", keeper, true)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_checks() {
        assert!(
            env_name("FAKE_HOME")
                && env_name("_X1")
                && !env_name("fake")
                && !env_name("1X")
                && !env_name("")
        );
        assert!(
            impl_name("fake-usage-v1") && !impl_name("Fake") && !impl_name("") && !impl_name("-x")
        );
        assert!(
            home_path("a/b.json")
                && !home_path("/abs")
                && !home_path("../x")
                && !home_path("a//b")
                && !home_path("./a")
        );
        assert!(
            json_pointer("/a/b~0c~1d")
                && !json_pointer("a")
                && !json_pointer("/a~2")
                && !json_pointer("/a~")
        );
        assert_eq!(
            placeholders("--dir={home}", &["home"]),
            Some(vec!["home".into()])
        );
        assert_eq!(
            placeholders("{session}{session}", &["session"]).map(|v| v.len()),
            Some(2)
        );
        assert_eq!(placeholders("{other}", &["home"]), None);
        assert_eq!(placeholders("{home", &["home"]), None);
        assert_eq!(placeholders("home}", &["home"]), None);
        assert_eq!(placeholders("plain", &["home"]), Some(vec![]));
        for good in [">=2.1.81", ">=1.2, <2", "=0.9", "<3"] {
            assert!(versions(good), "{good}");
        }
        for bad in ["", "2.1", ">=", ">=1.2.3.4", ">=1.x", "~1.2", ">=1,"] {
            assert!(!versions(bad), "{bad}");
        }
    }
}
