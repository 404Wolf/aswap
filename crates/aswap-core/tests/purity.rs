//! aswap-core stays pure and provider-neutral: no I/O, no clocks, no
//! provider names, no source file over 1000 lines.
use std::path::{Path, PathBuf};

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs" || e == "toml") {
            out.push(path);
        }
    }
}
fn all() -> Vec<(PathBuf, String)> {
    let mut files = Vec::new();
    sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() > 5, "found too few sources");
    files
        .into_iter()
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            (p, text)
        })
        .collect()
}

/// The first segment of every `std::`/`core::`/`alloc::` path in `text`,
/// with brace groups expanded (`std::{fmt, io::Write}` gives `fmt`, `io`).
fn std_modules(text: &str) -> Vec<String> {
    fn ident(s: &str) -> String {
        s.trim_start()
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect()
    }
    let mut found = Vec::new();
    for root in ["std::", "core::", "alloc::"] {
        let mut rest = text;
        while let Some(at) = rest.find(root) {
            let boundary = rest[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            let after = rest[at + root.len()..].trim_start();
            rest = &rest[at + root.len()..];
            if !boundary {
                continue;
            }
            if let Some(group) = after.strip_prefix('{') {
                // Top-level items of the (possibly nested) brace group.
                let (mut depth, mut item_start, mut items) = (0usize, 0usize, Vec::new());
                for (i, c) in group.char_indices() {
                    match c {
                        '{' => depth += 1,
                        '}' if depth == 0 => {
                            items.push(&group[item_start..i]);
                            break;
                        }
                        '}' => depth -= 1,
                        ',' if depth == 0 => {
                            items.push(&group[item_start..i]);
                            item_start = i + 1;
                        }
                        _ => {}
                    }
                }
                found.extend(items.into_iter().map(ident).filter(|m| !m.is_empty()));
            } else {
                found.push(ident(after));
            }
        }
    }
    found
}

#[test]
fn the_module_scan_sees_brace_groups() {
    let text = "use std::{fmt, io::Write as _};\nuse std::{collections::{BTreeMap}, process};\nlet x = mystd::fs;";
    assert_eq!(std_modules(text), ["fmt", "io", "collections", "process"]);
}

#[test]
fn no_io_or_clocks() {
    // Only these std modules (and only Duration from std::time).
    const ALLOWED: &[&str] = &[
        "fmt",
        "collections",
        "time",
        "cmp",
        "ops",
        "error",
        "str",
        "string",
        "vec",
        "iter",
        "convert",
        "borrow",
        "num",
        "char",
        "mem",
        "option",
        "result",
    ];
    const FORBIDDEN: &[&str] = &[
        "SystemTime",
        "Instant",
        "UNIX_EPOCH",
        "File::",
        "TcpStream",
        "UnixStream",
        "Command::",
        "env!(",
        "option_env!(",
        "include_bytes!(",
        "extern crate",
        "unsafe ",
    ];
    for (path, text) in all() {
        for module in std_modules(&text) {
            assert!(
                ALLOWED.contains(&module.as_str()),
                "{} uses std::{module}",
                path.display()
            );
        }
        for word in FORBIDDEN {
            assert!(!text.contains(word), "{} uses {word}", path.display());
        }
    }
}

#[test]
fn no_provider_names() {
    let providers: Vec<&str> = include_str!("data/provider-names.txt")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    assert!(providers.len() > 5, "provider name list is empty");
    for (path, text) in all() {
        let lower = text.to_lowercase();
        for name in &providers {
            assert!(!lower.contains(name), "{} names {name}", path.display());
        }
    }
}

#[test]
fn no_source_file_over_1000_lines() {
    for (path, text) in all() {
        assert!(
            text.lines().count() <= 1000,
            "{} has {} lines",
            path.display(),
            text.lines().count()
        );
    }
}
