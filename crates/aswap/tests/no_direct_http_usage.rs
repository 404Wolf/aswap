//! Automated guard enforcing the permanent repository rule banning direct
//! provider HTTP usage API calls in `crates/aswap/src/` (paths below are
//! relative to this crate) and in every other workspace crate's `src/`.
//!
//! `aswap` must always query provider usage through the official provider CLIs
//! (`claude`, `codex app-server`, `agy`). The only permitted HTTP client in
//! the workspace is OAuth token refresh in `crates/aswap/src/refresh.rs`.

use std::{
    fs,
    path::{Path, PathBuf},
};

// Build forbidden URL fragments cleanly so this guard covers every known
// direct provider usage/account HTTP endpoint.
const FORBIDDEN_FRAGMENTS: [&str; 11] = [
    concat!("api.anthropic", ".com/api/oauth/usage"),
    concat!("api.anthropic", ".com/api/oauth/profile"),
    concat!("api.anthropic", ".com"),
    concat!("/api/oauth/", "usage"),
    concat!("chatgpt", ".com/backend-api"),
    concat!("backend-api/", "wham/usage"),
    concat!("wham/", "usage"),
    concat!("claude", ".ai/api/organizations"),
    concat!("claude", ".ai/api/"),
    concat!("cloudcode-pa.google", "apis.com"),
    concat!("google", "apis.com/v1internal"),
];

const FORBIDDEN_CLIENTS: [&str; 9] = [
    "reqwest::",
    "use reqwest",
    "ureq::",
    "use ureq",
    "hyper::",
    "use hyper",
    "Command::new(\"curl\")",
    "Command::new(\"wget\")",
    "TcpStream::connect",
];

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

#[test]
fn no_forbidden_provider_http_usage_api_urls_in_src() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rs_files(&root.join("src"), &mut files);
    assert!(!files.is_empty(), "expected Rust source files under src/");

    let forbidden_fragments = FORBIDDEN_FRAGMENTS;

    let mut violations = Vec::new();
    for path in &files {
        let rel = rel_path(root, path);
        let content = fs::read_to_string(path).unwrap();
        let lower = content.to_ascii_lowercase();
        for (line_no, line) in lower.lines().enumerate() {
            for fragment in forbidden_fragments {
                if line.contains(fragment) {
                    violations.push(format!(
                        "{rel}:{}: forbidden endpoint `{fragment}`",
                        line_no + 1
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Direct provider HTTP usage API endpoints are permanently banned in src/:\n{}",
        violations.join("\n")
    );
}

#[test]
fn no_direct_http_clients_outside_oauth_refresh() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rs_files(&root.join("src"), &mut files);

    let forbidden_clients = FORBIDDEN_CLIENTS;

    let mut violations = Vec::new();
    for path in &files {
        let rel = rel_path(root, path);
        let content = fs::read_to_string(path).unwrap();
        if rel != "src/refresh.rs" {
            for (line_no, line) in content.lines().enumerate() {
                for marker in forbidden_clients {
                    if line.contains(marker) {
                        violations.push(format!(
                            "{rel}:{}: HTTP client `{marker}` is forbidden outside src/refresh.rs",
                            line_no + 1
                        ));
                    }
                }
            }
        }
        if matches!(
            rel.as_str(),
            "src/usage.rs" | "src/claude_usage.rs" | "src/agy.rs" | "src/agy_keeper.rs"
        ) {
            for (line_no, line) in content.lines().enumerate() {
                let lower = line.to_ascii_lowercase();
                if lower.contains("http://") || lower.contains("https://") {
                    violations.push(format!(
                        "{rel}:{}: direct HTTP(S) URL is forbidden in usage polling modules",
                        line_no + 1
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Direct HTTP usage polling is permanently banned; use the official provider CLIs:\n{}",
        violations.join("\n")
    );
}

#[test]
fn refresh_rs_only_contacts_documented_oauth_token_endpoints() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let content = fs::read_to_string(root.join("src/refresh.rs")).unwrap();
    let allowed = [
        "https://platform.claude.com/v1/oauth/token",
        "https://auth.openai.com/oauth/token",
    ];

    let mut violations = Vec::new();
    for (line_no, line) in content.lines().enumerate() {
        for scheme in ["https://", "http://"] {
            let mut rest = line;
            while let Some(pos) = rest.find(scheme) {
                let candidate = &rest[pos..];
                let end = candidate
                    .find(['"', '\'', ' ', ')', ']', ',', ';'])
                    .unwrap_or(candidate.len());
                let url = &candidate[..end];
                if !allowed.contains(&url) {
                    violations.push(format!(
                        "src/refresh.rs:{}: unallowlisted URL `{url}`",
                        line_no + 1
                    ));
                }
                rest = &candidate[end..];
            }
        }
    }

    assert!(
        violations.is_empty(),
        "src/refresh.rs may only reference documented OAuth token refresh endpoints:\n{}",
        violations.join("\n")
    );
}

/// The other workspace crates (aswapd and its libraries) get no HTTP client
/// at all and no provider usage endpoint: OAuth refresh stays in aswap.
#[test]
fn other_workspace_crates_have_no_http_clients_or_usage_endpoints() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in fs::read_dir(crates).unwrap() {
        let dir = entry.unwrap().path();
        if dir.file_name().is_some_and(|n| n != "aswap") && dir.join("src").is_dir() {
            collect_rs_files(&dir.join("src"), &mut files);
        }
    }
    assert!(
        files.len() >= 7,
        "expected the other workspace crates under {}",
        crates.display()
    );

    let mut violations = Vec::new();
    for path in &files {
        let rel = rel_path(crates, path);
        let content = fs::read_to_string(path).unwrap();
        for (line_no, line) in content.lines().enumerate() {
            let lower = line.to_ascii_lowercase();
            for fragment in FORBIDDEN_FRAGMENTS {
                if lower.contains(fragment) {
                    violations.push(format!(
                        "crates/{rel}:{}: forbidden endpoint `{fragment}`",
                        line_no + 1
                    ));
                }
            }
            for marker in FORBIDDEN_CLIENTS {
                if line.contains(marker) {
                    violations.push(format!(
                        "crates/{rel}:{}: HTTP client `{marker}` is forbidden",
                        line_no + 1
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Direct HTTP is permanently banned outside crates/aswap/src/refresh.rs:\n{}",
        violations.join("\n")
    );
}
