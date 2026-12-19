//! Shared test helpers for every kind: the golden-screen harness and the
//! `access_only` property check. Use with `mod support;` from a test file.
//!
//! Golden screens (spec section 14) live at
//! `tests/screens/<kind>/<parser>/<case>.screen`, each with a
//! `<case>.expect.json`. A `.screen` is the screen's logical lines, written
//! by hand after the real layout (synthetic: no real account, email or
//! usage). [`render`] lays it out at each of [`SIZES`], wrapping long lines
//! at word boundaries like a TUI does, and the parser must give the
//! expectation at every size.
//!
//! Expectations: for a usage parser (`usage.parser`)
//! `{"now": <unix s>, "read": <ScreenRead>}`; for a limit-screen classifier
//! (`run.limit_screen`) `{"events": [<RunEvent>...]}`. Every parser has a
//! golden for each of its outcomes ([`USAGE_OUTCOMES`],
//! [`LIMIT_OUTCOMES`]).
#![allow(dead_code)] // each test file uses part of it

use aswap_core::{RunEvent, Screen, ScreenRead, Secret};
use aswap_kinds::AccountKind;
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Columns and rows every golden is rendered at.
pub const SIZES: [(u16, u16); 2] = [(80, 24), (200, 60)];

/// The outcomes a usage parser must have goldens for.
pub const USAGE_OUTCOMES: [&str; 4] = ["usage", "not-yet", "login-required", "unrecognized"];
/// The outcomes a limit-screen classifier must have goldens for: no event,
/// and each event.
pub const LIMIT_OUTCOMES: [&str; 5] = ["none", "limit", "login-expired", "model-rejected", "idle"];

/// `tests/screens` of this crate.
pub fn screens_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/screens")
}

/// Lays `text` out on a `cols` x `rows` screen: a line longer than `cols`
/// wraps at spaces onto rows indented like the line (a word longer than a
/// row is cut). When the rows overflow, the screen shows the last `rows`
/// (scrolled, as a terminal does).
pub fn render(text: &str, cols: u16, rows: u16) -> Screen {
    let width = usize::from(cols);
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.chars().count() <= width {
            out.push(line.to_owned());
            continue;
        }
        let indent = line
            .chars()
            .take_while(|c| *c == ' ')
            .count()
            .min(width / 2);
        let pad = " ".repeat(indent);
        let mut row = pad.clone();
        for word in line.split(' ').filter(|w| !w.is_empty()) {
            let mut word: Vec<char> = word.chars().collect();
            loop {
                let used = row.chars().count();
                let gap = usize::from(used > indent);
                if used + gap + word.len() <= width {
                    if gap == 1 {
                        row.push(' ');
                    }
                    row.extend(word.iter());
                    break;
                }
                if used > indent {
                    out.push(std::mem::replace(&mut row, pad.clone()));
                    continue;
                }
                // A word longer than a whole row: cut it.
                let room = width - used;
                row.extend(word.drain(..room));
                out.push(std::mem::replace(&mut row, pad.clone()));
            }
        }
        if row.chars().count() > indent {
            out.push(row);
        }
    }
    let skip = out.len().saturating_sub(usize::from(rows));
    Screen::new(cols, rows, &out[skip..])
}

/// What a parser id does, by the manifest field that names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Usage,
    Limit,
}

/// Every parser a kind's manifest names, with its role.
pub fn parsers(kind: &dyn AccountKind) -> Vec<(String, Role)> {
    let m = kind.manifest();
    vec![
        (m.usage.parser.clone(), Role::Usage),
        (m.run.limit_screen.clone(), Role::Limit),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UsageExpect {
    now: u64,
    read: ScreenRead,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitExpect {
    events: Vec<RunEvent>,
}

fn event_outcome(event: &RunEvent) -> &'static str {
    match event {
        RunEvent::Limit { .. } => "limit",
        RunEvent::LoginExpired => "login-expired",
        RunEvent::ModelRejected => "model-rejected",
        RunEvent::Idle => "idle",
        RunEvent::Turn { .. } => "turn",
        RunEvent::Progress { .. } => "progress",
    }
}
fn read_outcome(read: &ScreenRead) -> &'static str {
    match read {
        ScreenRead::Usage(_) => "usage",
        ScreenRead::NotYet => "not-yet",
        ScreenRead::LoginRequired => "login-required",
        ScreenRead::Unrecognized => "unrecognized",
    }
}

/// Runs every golden of one parser of `kind` at every size. Returns the
/// outcomes the goldens cover; failures are collected into `failures`
/// (case, size and the parsed values; never the screen).
pub fn check_parser(
    kind: &dyn AccountKind,
    parser: &str,
    role: Role,
    failures: &mut Vec<String>,
) -> Vec<&'static str> {
    let dir = screens_dir()
        .join(kind.manifest().kind.id.as_str())
        .join(parser);
    let mut cases: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|_| panic!("no goldens at {}", dir.display()))
        .map(|e| e.unwrap().path())
        .collect();
    cases.sort();
    let mut covered = Vec::new();
    for path in &cases {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if let Some(case) = name.strip_suffix(".expect.json") {
            if !dir.join(format!("{case}.screen")).is_file() {
                failures.push(format!("{}: expectation without a screen", path.display()));
            }
            continue;
        }
        let Some(case) = name.strip_suffix(".screen") else {
            failures.push(format!("{}: not a golden file", path.display()));
            continue;
        };
        let text = std::fs::read_to_string(path).unwrap();
        let expect_path = dir.join(format!("{case}.expect.json"));
        let Ok(expect) = std::fs::read_to_string(&expect_path) else {
            failures.push(format!("{}: no expectation", path.display()));
            continue;
        };
        let label = format!("{}/{parser}/{case}", kind.manifest().kind.id);
        for (cols, rows) in SIZES {
            let screen = render(&text, cols, rows);
            match role {
                Role::Usage => {
                    let expect: UsageExpect = serde_json::from_str(&expect)
                        .unwrap_or_else(|e| panic!("{label}: bad expectation: {e}"));
                    let read = kind.read_usage(&screen, expect.now);
                    if let ScreenRead::Usage(usage) = &read
                        && let Err(e) = usage.check()
                    {
                        failures.push(format!("{label} {cols}x{rows}: breaks the contract: {e}"));
                    }
                    if read != expect.read {
                        failures.push(format!(
                            "{label} {cols}x{rows}:\n  expected {}\n  parsed   {}",
                            serde_json::to_string(&expect.read).unwrap(),
                            serde_json::to_string(&read).unwrap()
                        ));
                    }
                    covered.push(read_outcome(&expect.read));
                }
                Role::Limit => {
                    let expect: LimitExpect = serde_json::from_str(&expect)
                        .unwrap_or_else(|e| panic!("{label}: bad expectation: {e}"));
                    let events = kind.classify(&screen);
                    if events != expect.events {
                        failures.push(format!(
                            "{label} {cols}x{rows}:\n  expected {}\n  parsed   {}",
                            serde_json::to_string(&expect.events).unwrap(),
                            serde_json::to_string(&events).unwrap()
                        ));
                    }
                    if expect.events.is_empty() {
                        covered.push("none");
                    }
                    covered.extend(expect.events.iter().map(event_outcome));
                }
            }
        }
    }
    covered.sort();
    covered.dedup();
    covered
}

/// A small deterministic generator for property tests (SplitMix64).
pub struct Rng {
    state: u64,
    /// Every refresh secret handed out so far.
    pub secrets: Vec<String>,
}
impl Rng {
    pub fn new(seed: u64) -> Self {
        Self {
            state: seed,
            secrets: Vec::new(),
        }
    }
    pub fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// A number below `n`.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    pub fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
    /// A fresh synthetic refresh secret, remembered in [`Rng::secrets`].
    pub fn refresh_secret(&mut self) -> String {
        let secret = aswap_testkit::creds::token("refresh", self.next());
        self.secrets.push(secret.clone());
        secret
    }
    /// A synthetic opaque value (never a refresh secret).
    pub fn value(&mut self) -> Value {
        match self.below(4) {
            0 => Value::from(self.next() >> 12),
            1 => Value::from(self.chance(2)),
            2 => Value::Null,
            _ => Value::from(aswap_testkit::creds::token("value", self.next())),
        }
    }
}

/// Key spellings a refresh-capable field goes by.
pub const REFRESH_KEYS: [&str; 5] = [
    "refreshToken",
    "refresh_token",
    "RefreshToken",
    "REFRESH_TOKEN",
    "refresh",
];

/// Adds refresh-capable fields at random places in `value`: in objects
/// (nested ones too) and in arrays of objects, each with a fresh secret.
pub fn salt(value: &mut Value, rng: &mut Rng, depth: u32) {
    match value {
        Value::Object(map) => {
            for v in map.values_mut() {
                salt(v, rng, depth + 1);
            }
            if rng.chance(2) {
                let key = REFRESH_KEYS[rng.below(REFRESH_KEYS.len() as u64) as usize];
                map.insert(key.into(), rng.refresh_secret().into());
            }
            if depth < 3 && rng.chance(4) {
                let key = format!("extra{}", rng.below(1000));
                let mut nested = serde_json::json!({});
                salt(&mut nested, rng, depth + 1);
                map.insert(key, Value::Array(vec![nested, rng.value()]));
            }
        }
        Value::Array(items) => {
            for v in items {
                salt(v, rng, depth + 1);
            }
        }
        _ => {}
    }
}

/// Whether `key` names a refresh-capable field.
pub fn refresh_key(key: &str) -> bool {
    key.to_ascii_lowercase().contains("refresh")
}

/// The property every kind's `access_only` keeps (spec section 14 tier 2):
/// for `cases` generated logins (`make`, then [`salt`]ed with more refresh
/// fields), the access-only form succeeds, contains no refresh secret
/// anywhere, and every refresh-named field left holds one of
/// `allowed_sentinels` (public, non-credential values such as an empty
/// string). Returns how many cases ran.
pub fn check_access_only(
    kind: &dyn AccountKind,
    cases: u64,
    allowed_sentinels: &[&str],
    make: impl Fn(&mut Rng) -> Value,
) -> u64 {
    for seed in 0..cases {
        let mut rng = Rng::new(seed);
        let mut login = make(&mut rng);
        salt(&mut login, &mut rng, 0);
        let creds = Secret::new(serde_json::to_vec(&login).unwrap());
        let out = kind
            .access_only(&creds)
            .unwrap_or_else(|e| panic!("seed {seed}: access_only failed: {e}"));
        let bytes = out.expose();
        for secret in &rng.secrets {
            assert!(
                !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                "seed {seed}: a refresh secret survived access_only"
            );
        }
        let json: Value = serde_json::from_slice(bytes)
            .unwrap_or_else(|_| panic!("seed {seed}: access_only output is not JSON"));
        let mut stack = vec![&json];
        while let Some(v) = stack.pop() {
            match v {
                Value::Object(map) => {
                    for (k, v) in map {
                        if refresh_key(k) {
                            let ok = v.as_str().is_some_and(|s| allowed_sentinels.contains(&s));
                            assert!(ok, "seed {seed}: refresh field {k:?} left with a value");
                        }
                        stack.push(v);
                    }
                }
                Value::Array(items) => stack.extend(items),
                _ => {}
            }
        }
    }
    cases
}
