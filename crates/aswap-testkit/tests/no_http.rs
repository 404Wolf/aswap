//! The no-HTTP guard (docs/ASWAPD-DESIGN.md rule 1 and section 14): aswap
//! never talks to an AI provider. Provider CLIs make every provider request,
//! including their own token refresh, so the `aswap` and `aswapd` binaries
//! carry no HTTP client, the sources name no provider endpoint, and nothing
//! opens a TCP connection except the hub link (P7b; none yet).
//!
//! It runs in `cargo test` and, through the Nix `tests` and `no-http`
//! checks, in `nix flake check`. Never disable or weaken it.

use std::{
    collections::{BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Crates that are, or pull in, an HTTP client.
const DENIED_CRATES: [&str; 14] = [
    "reqwest",
    "hyper",
    "h2",
    "ureq",
    "isahc",
    "curl",
    "curl-sys",
    "attohttpc",
    "surf",
    "http-body",
    "hyper-util",
    "tower-http",
    "tonic",
    // Also the whole hyper family under its other names.
    "hyper-rustls",
];

/// Provider domains no source may address (`https?://` to any of them, or a
/// subdomain). The list is test data so that this file names no provider
/// (the structure guard keeps provider names to `aswap-kinds` and test data).
const PROVIDER_DOMAINS_FILE: &str = include_str!("../testdata/no-http/provider-domains.txt");

fn provider_domains() -> Vec<&'static str> {
    let domains: Vec<_> = PROVIDER_DOMAINS_FILE
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    assert!(domains.len() >= 7, "the provider domain list is complete");
    domains
}

/// Provider API paths, without a scheme: a URL assembled from parts still
/// contains one of these.
const PROVIDER_PATHS: [&str; 5] = [
    "/api/oauth/",
    "/backend-api/",
    "wham/usage",
    "/v1internal",
    "/oauth/token",
];

/// Ways to reach the network without a crate.
const DENIED_CALLS: [&str; 3] = [
    "TcpStream::connect",
    "Command::new(\"curl\")",
    "Command::new(\"wget\")",
];

/// Where `TcpStream::connect` may appear: only `aswap-proto`'s hub link, to
/// the enrolled hub address. The link does not exist yet (P7b): nowhere.
const TCP_CONNECT_ALLOWED: [&str; 0] = [];

/// What the binaries must not contain.
const DENIED_SYMBOLS: [&str; 2] = ["reqwest", "hyper::"];

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/aswap-testkit is two levels below the workspace")
        .to_owned()
}

/// The host's target triple, as `rustc -vV` reports it.
fn host() -> String {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc).arg("-vV").output().expect("rustc runs");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .expect("rustc -vV names the host")
        .to_owned()
}

/// No HTTP-client crate anywhere in the lock file: every platform, every
/// workspace member, dev-dependencies included (tests make no provider
/// request either).
#[test]
fn the_lock_file_has_no_http_client() {
    let lock = fs::read_to_string(workspace().join("Cargo.lock")).unwrap();
    let denied: Vec<_> = lock
        .lines()
        .filter_map(|line| line.strip_prefix("name = \""))
        .map(|name| name.trim_end_matches('"'))
        .filter(|name| DENIED_CRATES.contains(name))
        .collect();
    assert!(
        denied.is_empty(),
        "Cargo.lock has HTTP clients (spec rule 1): {denied:?}"
    );
}

/// What `aswap` and `aswapd` link or run at build time, from `cargo
/// metadata` for the host (offline: only the host's packages are fetched).
#[test]
fn the_binaries_depend_on_no_http_client() {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--locked", "--offline"])
        .args(["--filter-platform", &host()])
        .arg("--manifest-path")
        .arg(workspace().join("Cargo.toml"))
        .output()
        .expect("cargo metadata runs");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let names: HashMap<&str, &str> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap(), p["name"].as_str().unwrap()))
        .collect();
    let nodes: HashMap<&str, &serde_json::Value> = metadata["resolve"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| (n["id"].as_str().unwrap(), n))
        .collect();
    for root in ["aswap", "aswapd"] {
        let id = metadata["workspace_members"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|id| id.as_str())
            .find(|id| names.get(id) == Some(&root))
            .unwrap_or_else(|| panic!("{root} is a workspace member"));
        // Everything the binary links or runs at build time: normal and
        // build edges, transitively (dev edges never reach a binary).
        let mut seen = BTreeSet::new();
        let mut queue = vec![(id, vec![root])];
        let mut denied = Vec::new();
        while let Some((id, path)) = queue.pop() {
            if !seen.insert(id) {
                continue;
            }
            let name = names[id];
            if DENIED_CRATES.contains(&name) {
                denied.push(path.join(" -> "));
            }
            for dep in nodes[id]["deps"].as_array().unwrap() {
                let shipped = dep["dep_kinds"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|k| k["kind"].is_null() || k["kind"] == "build");
                if shipped {
                    let next = dep["pkg"].as_str().unwrap();
                    let mut next_path = path.clone();
                    next_path.push(names[next]);
                    queue.push((next, next_path));
                }
            }
        }
        assert!(
            denied.is_empty(),
            "{root} depends on an HTTP client (spec rule 1):\n{}",
            denied.join("\n")
        );
    }
}

/// A Rust source file with its `#[cfg(test)]` items blanked out, and the
/// module files those items declare (test data, not shipped code).
struct Source {
    shipped: String,
    test_modules: Vec<PathBuf>,
}

/// Index just past a string, char literal, comment or other token starting
/// at `i`, skipping what it contains. Lifetimes and plain characters advance
/// by one character.
fn skip_token(s: &[char], i: usize) -> usize {
    let at = |j: usize| s.get(j).copied();
    match (s[i], at(i + 1)) {
        ('/', Some('/')) => (i..s.len()).find(|&j| s[j] == '\n').unwrap_or(s.len()),
        ('/', Some('*')) => {
            let mut depth = 0;
            let mut j = i;
            while j < s.len() {
                if s[j] == '/' && at(j + 1) == Some('*') {
                    depth += 1;
                    j += 2;
                } else if s[j] == '*' && at(j + 1) == Some('/') {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        return j;
                    }
                } else {
                    j += 1;
                }
            }
            s.len()
        }
        ('"', _) => {
            let mut j = i + 1;
            while j < s.len() && s[j] != '"' {
                j += if s[j] == '\\' { 2 } else { 1 };
            }
            j + 1
        }
        ('r', Some('#' | '"'))
            if starts_word(s, i) || (i > 0 && s[i - 1] == 'b' && starts_word(s, i - 1)) =>
        {
            let hashes = (i + 1..s.len()).take_while(|&j| s[j] == '#').count();
            let open = i + 1 + hashes;
            if at(open) != Some('"') {
                return i + 1;
            }
            let mut j = open + 1;
            while j < s.len() {
                if s[j] == '"' && (1..=hashes).all(|h| at(j + h) == Some('#')) {
                    return j + 1 + hashes;
                }
                j += 1;
            }
            s.len()
        }
        ('\'', Some('\\')) => {
            let mut j = i + 3;
            while j < s.len() && s[j] != '\'' {
                j += 1;
            }
            j + 1
        }
        ('\'', Some(_)) if at(i + 2) == Some('\'') => i + 3,
        _ => i + 1,
    }
}

/// Whether `s[i]` begins an identifier-like word (no word character before).
fn starts_word(s: &[char], i: usize) -> bool {
    i == 0 || !(s[i - 1].is_alphanumeric() || s[i - 1] == '_')
}

fn parse(path: &Path) -> Source {
    let text = fs::read_to_string(path).unwrap();
    let s: Vec<char> = text.chars().collect();
    let marker: Vec<char> = "#[cfg(test)]".chars().collect();
    let mut keep = vec![true; s.len()];
    let mut test_modules = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if !s[i..].starts_with(&marker) {
            i = skip_token(&s, i);
            continue;
        }
        let start = i;
        i += marker.len();
        // Further attributes: note a `#[path = "..."]`.
        let mut module_path = None;
        loop {
            while i < s.len() && s[i].is_whitespace() {
                i += 1;
            }
            if !(s.get(i) == Some(&'#') && s.get(i + 1) == Some(&'[')) {
                break;
            }
            let end = (i..s.len()).find(|&j| s[j] == ']').unwrap();
            let attribute: String = s[i..=end].iter().collect();
            if let Some(rest) = attribute.strip_prefix("#[path = \"") {
                module_path = Some(rest.trim_end_matches("\"]").to_owned());
            }
            i = end + 1;
        }
        // The item: up to its `;` or its matched braces.
        let item_start = i;
        let mut depth = 0;
        while i < s.len() {
            match s[i] {
                ';' if depth == 0 => {
                    i += 1;
                    break;
                }
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                _ => {}
            }
            i = skip_token(&s, i);
        }
        let item: String = s[item_start..i].iter().collect();
        if let Some(name) = item
            .trim()
            .strip_prefix("mod ")
            .and_then(|rest| rest.strip_suffix(';'))
        {
            let dir = path.parent().unwrap();
            let stem = path.file_stem().unwrap().to_str().unwrap();
            test_modules.push(match module_path {
                Some(relative) => dir.join(relative),
                None if matches!(stem, "lib" | "main" | "mod") => dir.join(format!("{name}.rs")),
                None => dir.join(stem).join(format!("{name}.rs")),
            });
        }
        keep[start..i].iter_mut().for_each(|k| *k = false);
    }
    Source {
        shipped: s
            .iter()
            .zip(&keep)
            .map(|(&c, &k)| if k || c == '\n' { c } else { ' ' })
            .collect(),
        test_modules,
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Directories directly under a crate root that hold no shipped code: test
/// targets, benches, examples, test data (as the structure guard defines
/// it) and build output.
fn unshipped_root_dir(name: &str) -> bool {
    matches!(name, "tests" | "benches" | "examples" | "target")
        || aswap_testkit::guards::TEST_DATA_DIRS.contains(&name)
        || name.starts_with("golden")
}

/// Every shipped `.rs` file under `crates/*/`: `src/`, and any other layout
/// (such as `aswap-kinds/kinds/`), but nothing under a directory that
/// [`unshipped_root_dir`] names. Sorted.
fn shipped_rust_files(crates: &Path) -> Vec<PathBuf> {
    let mut crate_dirs: Vec<_> = fs::read_dir(crates)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    crate_dirs.sort();
    let mut files = Vec::new();
    for dir in crate_dirs {
        let mut entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            let name = path.file_name().unwrap().to_string_lossy();
            if path.is_dir() {
                if !unshipped_root_dir(&name) {
                    rust_files(&path, &mut files);
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    files
}

/// Every shipped `.rs` file (see [`shipped_rust_files`]), each as (path
/// relative to the workspace, whole text, shipped text). Files only
/// compiled under `cfg(test)` have an empty shipped text.
fn sources() -> Vec<(String, String, String)> {
    let root = workspace();
    let files = shipped_rust_files(&root.join("crates"));
    assert!(
        files.len() > 8,
        "expected the workspace sources under {}",
        root.display()
    );
    let parsed: Vec<_> = files.iter().map(|f| (f, parse(f))).collect();
    let test_only: BTreeSet<_> = parsed
        .iter()
        .flat_map(|(_, p)| p.test_modules.iter().cloned())
        .collect();
    parsed
        .into_iter()
        .map(|(file, source)| {
            let relative = file.strip_prefix(&root).unwrap().display().to_string();
            let text = fs::read_to_string(file).unwrap();
            let shipped = if test_only.contains(file) {
                String::new()
            } else {
                source.shipped
            };
            (relative, text, shipped)
        })
        .collect()
}

/// Provider URLs (`https?://` to a denied domain) and API paths in `text`.
fn provider_addresses(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut found = Vec::new();
    for scheme in ["http://", "https://"] {
        for (at, _) in lower.match_indices(scheme) {
            let host: String = lower[at + scheme.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
                .collect();
            let host = host.trim_end_matches('.');
            if provider_domains()
                .iter()
                .any(|d| host == *d || host.ends_with(&format!(".{d}")))
            {
                found.push(format!("{scheme}{host}"));
            }
        }
    }
    for path in PROVIDER_PATHS {
        if lower.contains(path) {
            found.push(path.to_owned());
        }
    }
    found
}

/// The one file that may name a provider host without a scheme: one
/// provider's identity claims are JSON objects keyed by a URL, read through
/// JSON pointers (`/https:~1~1api.<domain>~1auth`). Only that form is
/// allowed.
const CLAIM_KEY_FILE: &str = "crates/aswap/src/identity.rs";
const CLAIM_KEY_PREFIX: &str = "https:~1~1";

/// Provider host names without a scheme (`api.<domain>`, assembled into a
/// URL elsewhere): a denied domain or a subdomain of one, as a whole
/// token. With `claim_keys`, a host inside a JSON-pointer claim key is
/// allowed.
fn bare_provider_hosts(text: &str, claim_keys: bool) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let host_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-');
    let mut found = Vec::new();
    for domain in provider_domains() {
        for (at, _) in lower.match_indices(domain) {
            let end = at + domain.len();
            // `Provider::Name.command` is no host: the token must end here.
            if lower[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            {
                continue;
            }
            let start = lower[..at]
                .char_indices()
                .rev()
                .take_while(|&(_, c)| host_char(c))
                .last()
                .map_or(at, |(i, _)| i);
            let host = lower[start..end].trim_start_matches(['.', '-']);
            if host != domain && !host.ends_with(&format!(".{domain}")) {
                continue;
            }
            let subdomain_of = |h: &str| h == domain || h.ends_with(&format!(".{domain}"));
            if claim_keys
                && let Some(p) = lower[..at].rfind(CLAIM_KEY_PREFIX)
                && let key = &lower[p + CLAIM_KEY_PREFIX.len()..end]
                && key.chars().all(host_char)
                && subdomain_of(key)
            {
                continue;
            }
            found.push(host.to_owned());
        }
    }
    found
}

#[test]
fn shipped_sources_address_no_provider() {
    let mut violations = Vec::new();
    for (file, _, shipped) in sources() {
        let claim_keys = file == CLAIM_KEY_FILE;
        for (n, line) in shipped.lines().enumerate() {
            for address in provider_addresses(line) {
                violations.push(format!("{file}:{}: {address}", n + 1));
            }
            for host in bare_provider_hosts(line, claim_keys) {
                violations.push(format!("{file}:{}: {host}", n + 1));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "provider endpoints in shipped sources (spec rule 1):\n{}",
        violations.join("\n")
    );
}

#[test]
fn nothing_opens_a_connection_outside_the_hub_link() {
    let mut violations = Vec::new();
    for (file, text, _) in sources() {
        for (n, line) in text.lines().enumerate() {
            for call in DENIED_CALLS {
                let allowed =
                    call == "TcpStream::connect" && TCP_CONNECT_ALLOWED.contains(&file.as_str());
                if line.contains(call) && !allowed {
                    violations.push(format!("{file}:{}: {call}", n + 1));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "network calls outside the hub link (spec rule 1):\n{}",
        violations.join("\n")
    );
}

/// The `aswap` and `aswapd` executables built next to this test. `cargo
/// test --workspace` builds `aswap` for its own integration tests; `aswapd`
/// is scanned once built. Run alone (`cargo test -p aswap-testkit`) there
/// may be none: the test then says it skipped. The Nix `no-http` check
/// scans both installed binaries unconditionally and is authoritative.
#[test]
fn the_built_binaries_contain_no_http_client() {
    let exe = std::env::current_exe().unwrap();
    let dir = exe
        .parent()
        .and_then(Path::parent)
        .expect("tests run from <target>/<profile>/deps");
    let binaries: Vec<_> = ["aswap", "aswapd"]
        .iter()
        .map(|name| dir.join(name))
        .filter(|path| path.is_file())
        .collect();
    if binaries.is_empty() {
        eprintln!(
            "SKIPPED: no aswap or aswapd binary in {}; run `cargo test --workspace` \
             (the Nix no-http check scans the installed binaries)",
            dir.display()
        );
        return;
    }
    for binary in binaries {
        let bytes = fs::read(&binary).unwrap();
        for symbol in DENIED_SYMBOLS {
            assert!(
                !bytes
                    .windows(symbol.len())
                    .any(|window| window == symbol.as_bytes()),
                "{} contains `{symbol}` (spec rule 1)",
                binary.display()
            );
        }
    }
}

/// The guard's self-test cases (`testdata/no-http/cases.toml`).
#[derive(serde::Deserialize)]
struct Cases {
    address: Vec<AddressCase>,
    host: Vec<HostCase>,
    parse: ParseCase,
    layout: LayoutCase,
}

/// Files created under a temporary `crates/`, and which of them the scan
/// must list as shipped (sorted).
#[derive(serde::Deserialize)]
struct LayoutCase {
    files: Vec<String>,
    shipped: Vec<String>,
}

#[derive(serde::Deserialize)]
struct AddressCase {
    input: String,
    found: Vec<String>,
}

#[derive(serde::Deserialize)]
struct HostCase {
    input: String,
    claim_keys: bool,
    found: Vec<String>,
}

#[derive(serde::Deserialize)]
struct ParseCase {
    shipped_addresses: Vec<String>,
    shipped_contains: String,
}

#[test]
fn the_guard_recognizes_what_it_forbids() {
    let cases: Cases = toml::from_str(include_str!("../testdata/no-http/cases.toml")).unwrap();
    assert!(cases.address.len() >= 4 && cases.host.len() >= 6);
    for case in &cases.address {
        assert_eq!(
            provider_addresses(&case.input),
            case.found,
            "{}",
            case.input
        );
    }
    for case in &cases.host {
        assert_eq!(
            bare_provider_hosts(&case.input, case.claim_keys),
            case.found,
            "{} (claim keys: {})",
            case.input,
            case.claim_keys
        );
    }
    // Shipped code outside `src/` is scanned; tests and test data are not.
    let temp = tempfile::tempdir().unwrap();
    let crates = temp.path().join("crates");
    for file in &cases.layout.files {
        let path = crates.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "").unwrap();
    }
    let listed: Vec<String> = shipped_rust_files(&crates)
        .iter()
        .map(|p| p.strip_prefix(&crates).unwrap().display().to_string())
        .collect();
    assert_eq!(listed, cases.layout.shipped);

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let file = dir.join("sample.rs");
    fs::write(&file, include_str!("../testdata/no-http/sample.rs.txt")).unwrap();
    let source = parse(&file);
    assert_eq!(
        provider_addresses(&source.shipped),
        cases.parse.shipped_addresses
    );
    assert!(source.shipped.contains(&cases.parse.shipped_contains));
    assert_eq!(
        source.test_modules,
        [dir.join("sample/data.rs"), dir.join("sample/more.rs")]
    );
}
