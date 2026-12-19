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

#[test]
fn no_io_or_clocks() {
    const FORBIDDEN: &[&str] = &[
        "std::fs",
        "std::net",
        "std::process",
        "std::env",
        "std::io",
        "std::thread",
        "SystemTime",
        "Instant::now",
        "UNIX_EPOCH",
        "File::",
        "TcpStream",
        "UnixStream",
        "Command::",
        "env!(",
        "include_bytes!(",
        "unsafe ",
    ];
    for (path, text) in all() {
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
