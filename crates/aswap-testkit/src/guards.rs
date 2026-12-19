//! Workspace structure guards (spec §3).
//!
//! 1. Provider names appear only in `crates/aswap-kinds` and in test data
//!    (non-Rust files such as scenarios, fixtures and goldens).
//! 2. No Rust source file is over [`MAX_LINES`] lines.
//!
//! The guards always fail for every crate except the legacy client
//! (`crates/aswap`), so new crates cannot regress. The legacy crate is
//! warn-only until P11 rewrites it: flip [`MODE`] to [`Mode::Enforce`] then.
//! That constant is the single switch for the legacy part.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

/// Whether legacy-crate violations fail the guard test or are only reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Warn,
    Enforce,
}

/// THE switch for the legacy crate: `Warn` until P11, then `Enforce`.
/// Violations anywhere else always fail.
pub const MODE: Mode = Mode::Warn;

/// The legacy client crate, warn-only while [`MODE`] is [`Mode::Warn`].
pub const LEGACY_CRATE: &str = "aswap";

/// Longest allowed Rust source file.
pub const MAX_LINES: usize = 1000;

/// The one crate allowed to name a provider.
pub const KINDS_CRATE: &str = "aswap-kinds";

/// Provider names, from guard data (so this source names none).
pub fn provider_names() -> Vec<&'static str> {
    include_str!("../guards/provider-names.txt")
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|name| !name.is_empty())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rule {
    ProviderName,
    FileTooLong,
}

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Violation {
    pub rule: Rule,
    /// Path relative to the workspace root.
    pub path: PathBuf,
    /// First offending line (1-based); for `FileTooLong`, the line count.
    pub line: usize,
    /// Number of offending lines in the file (1 for `FileTooLong`).
    pub count: usize,
}

/// The workspace root, from this crate's manifest directory.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/aswap-testkit has a workspace root")
        .to_path_buf()
}

/// Scan `<root>/crates` (skipping `target`) for violations.
pub fn scan(root: &Path) -> io::Result<Vec<Violation>> {
    let names = provider_names();
    let mut files = Vec::new();
    collect(&root.join("crates"), &mut files)?;
    files.sort();
    let mut violations = Vec::new();
    for path in files {
        let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
        let is_rust = path.extension().is_some_and(|e| e == "rs");
        let is_manifest = path.file_name().is_some_and(|n| n == "Cargo.toml");
        if !is_rust && !is_manifest {
            continue; // test data, docs, scenarios, goldens
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => continue,
            Err(error) => return Err(error),
        };
        let lines = text.lines().count();
        if is_rust && lines > MAX_LINES {
            violations.push(Violation {
                rule: Rule::FileTooLong,
                path: relative.clone(),
                line: lines,
                count: 1,
            });
        }
        if in_kinds_crate(&relative) {
            continue;
        }
        let hits: Vec<usize> = text
            .lines()
            .enumerate()
            .filter(|(_, line)| names_provider(line, &names))
            .map(|(index, _)| index + 1)
            .collect();
        if let Some(&first) = hits.first() {
            violations.push(Violation {
                rule: Rule::ProviderName,
                path: relative,
                line: first,
                count: hits.len(),
            });
        }
    }
    violations.sort();
    Ok(violations)
}

fn in_kinds_crate(relative: &Path) -> bool {
    in_crate(relative, KINDS_CRATE)
}

/// True for a workspace-relative path under `crates/<name>/`.
fn in_crate(relative: &Path, name: &str) -> bool {
    let mut parts = relative.components().map(|c| c.as_os_str());
    parts.next().is_some_and(|p| p == "crates") && parts.next().is_some_and(|p| p == name)
}

fn collect(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if entry.file_name() != "target" {
                collect(&path, files)?;
            }
        } else if kind.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

/// True when `line` contains a provider name as a word: alphanumeric runs,
/// also split at lower-to-upper case changes, compared case-insensitively
/// (`FooBar`, `foo_bar`, `foo-bar.com` and `FOOBAR` all match `foobar` or
/// its parts).
pub fn names_provider(line: &str, names: &[&str]) -> bool {
    line.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .any(|word| {
            let lower = word.to_ascii_lowercase();
            names.contains(&lower.as_str())
                || camel_parts(word).any(|part| names.contains(&part.to_ascii_lowercase().as_str()))
        })
}

fn camel_parts(word: &str) -> impl Iterator<Item = &str> {
    let bytes = word.as_bytes();
    let mut starts = vec![0];
    for i in 1..bytes.len() {
        if bytes[i].is_ascii_uppercase() && bytes[i - 1].is_ascii_lowercase() {
            starts.push(i);
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .copied()
        .chain([bytes.len()])
        .collect();
    starts.into_iter().zip(ends).map(move |(s, e)| &word[s..e])
}

/// True for a path inside the legacy crate (`crates/aswap/...`).
pub fn is_legacy(path: &Path) -> bool {
    in_crate(path, LEGACY_CRATE)
}

/// Whether `violation` fails the guard under `mode` (the legacy switch).
pub fn fails(violation: &Violation, mode: Mode) -> bool {
    !is_legacy(&violation.path) || mode == Mode::Enforce
}

/// Human-readable summary (paths and line numbers only; no file content).
/// Each line is tagged `FAIL` or `warn` under [`MODE`].
pub fn report(violations: &[Violation]) -> String {
    let count = |rule| violations.iter().filter(|v| v.rule == rule).count();
    let failing = violations.iter().filter(|v| fails(v, MODE)).count();
    let mut out = format!(
        "structure guards (legacy crates/{LEGACY_CRATE}: {}; elsewhere: enforced): \
         {} file(s) name a provider outside {KINDS_CRATE}, {} file(s) over {MAX_LINES} \
         lines; {failing} failing\n",
        match MODE {
            Mode::Warn => "warn-only until P11",
            Mode::Enforce => "enforced",
        },
        count(Rule::ProviderName),
        count(Rule::FileTooLong),
    );
    for violation in violations {
        let tag = if fails(violation, MODE) {
            "FAIL"
        } else {
            "warn"
        };
        let _ = match violation.rule {
            Rule::ProviderName => writeln!(
                out,
                "  {tag} provider-name {}:{} ({} line(s))",
                violation.path.display(),
                violation.line,
                violation.count
            ),
            Rule::FileTooLong => writeln!(
                out,
                "  {tag} too-long      {} ({} lines)",
                violation.path.display(),
                violation.line
            ),
        };
    }
    out
}

/// Scan the workspace, print the report, and fail on every violation
/// outside the legacy crate (and inside it too once [`MODE`] is
/// [`Mode::Enforce`]).
///
/// # Panics
///
/// When a violation fails (see [`fails`]), or the scan fails.
pub fn check_workspace() -> Vec<Violation> {
    let violations = scan(&workspace_root()).expect("scan workspace");
    if !violations.is_empty() {
        eprint!("{}", report(&violations));
        assert!(
            !violations.iter().any(|v| fails(v, MODE)),
            "structure guards failed (FAIL lines above)"
        );
    }
    violations
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_matching() {
        let names = ["acme", "zed"];
        assert!(names_provider("use acme::x;", &names));
        assert!(names_provider("struct AcmeUsage;", &names));
        assert!(names_provider("fn usage_from_acme()", &names));
        assert!(names_provider("\"https://api.acme.com\"", &names));
        assert!(names_provider("const ZED: u8 = 1;", &names));
        assert!(!names_provider("let acmes = zebra;", &names));
        assert!(!names_provider("hazed", &names));
    }

    #[test]
    fn names_are_loaded() {
        let names = provider_names();
        assert!(names.len() >= 6);
        assert!(
            names
                .iter()
                .all(|n| n.chars().all(|c| c.is_ascii_lowercase()))
        );
    }
}
