//! Shared helpers: fake-tui launch specs, the test manifest, conditions.
#![allow(dead_code)]

use aswap_core::Manifest;
use aswap_pty::LaunchSpec;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// A generous deadline: tests wait on conditions, never on time.
pub const LONG: Duration = Duration::from_secs(20);

pub fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

pub fn manifest() -> Manifest {
    Manifest::parse(include_str!("../data/fake.toml")).expect("test manifest")
}

/// fake-tui playing `scenario` (a path) in an empty environment, with its
/// input logged to `home/input.log`.
pub fn fake(scenario: &Path, home: &Path) -> LaunchSpec {
    let mut spec = LaunchSpec::new(aswap_testkit::fake_tui_bin());
    spec.env_clear = true;
    spec.env = vec![
        ("FAKE_TUI_SCENARIO".into(), scenario.into()),
        ("FAKE_TUI_HOME".into(), home.into()),
        ("FAKE_TUI_INPUT_LOG".into(), home.join("input.log").into()),
    ];
    spec.cwd = Some(home.to_path_buf());
    spec.size = [80, 24];
    spec
}

/// `sh -c script` with our PATH (for `sleep`), in an empty environment.
pub fn sh(script: &str, home: &Path, extra: &[(&str, &Path)]) -> LaunchSpec {
    let mut spec = LaunchSpec::new("/bin/sh");
    spec.args = vec!["-c".into(), script.into()];
    spec.env_clear = true;
    let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    spec.env = vec![("PATH".into(), path)];
    for (k, v) in extra {
        spec.env.push(((*k).into(), (*v).into()));
    }
    spec.cwd = Some(home.to_path_buf());
    spec
}

/// Waits (up to [`LONG`]) for `cond`.
pub fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < LONG, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The state letter of process `pid` (`R`, `S`, `Z`, ...), none once gone.
pub fn state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 2..].chars().next()
}

/// Gone or a zombie (reaped by someone else soon).
pub fn dead(pid: u32) -> bool {
    matches!(state(pid), None | Some('Z' | 'X'))
}

pub fn input_log(home: &Path) -> String {
    std::fs::read_to_string(home.join("input.log")).unwrap_or_default()
}
