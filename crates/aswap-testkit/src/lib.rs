//! aswap test helpers (dev-dependency only).
//!
//! - [`scenario`] and the `fake-tui` binary: a scripted stand-in for any
//!   provider TUI (spec §14 "Testkit"), selected through `ASWAP_*_BIN`.
//! - [`stream`]: checks the fake-tui's numbered output stream for lost or
//!   duplicated bytes.
//! - [`TempHome`], [`TempStore`], [`TempPg`]: isolated temporary homes,
//!   store directories and a unix-socket-only Postgres.
//! - [`creds`]: synthetic credentials (fake JWTs, `example.invalid` emails).
//! - [`guards`]: workspace structure guards (provider names, file length).
//!
//! Provider-neutral: no provider is named here; scenario content (the
//! synthetic screens) is test data.

pub mod creds;
pub mod fake_tui;
pub mod guards;
mod home;
mod pg;
pub mod process;
pub mod scenario;
mod store;
pub mod stream;

pub use home::TempHome;
pub use pg::TempPg;
pub use store::TempStore;

use std::path::PathBuf;

/// Directory of the bundled scenarios (`basic.toml`, `stream.toml`, ...).
pub fn scenarios_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scenarios")
}

/// Path of the bundled scenario `name` (without `.toml`).
pub fn scenario_path(name: &str) -> PathBuf {
    scenarios_dir().join(format!("{name}.toml"))
}

/// Environment variable that overrides where [`fake_tui_bin`] looks.
pub const FAKE_TUI_BIN_ENV: &str = "ASWAP_TESTKIT_FAKE_TUI";

/// Path of the `fake-tui` binary built by this workspace.
///
/// Integration tests of this crate should prefer
/// `env!("CARGO_BIN_EXE_fake-tui")`. Other crates' tests call this: it finds
/// the binary next to the running test executable (Cargo puts test binaries
/// in `<profile>/deps` and binaries in `<profile>`), or at
/// `$ASWAP_TESTKIT_FAKE_TUI`.
///
/// # Panics
///
/// When the binary is not built (`cargo test --workspace` builds it).
pub fn fake_tui_bin() -> PathBuf {
    if let Some(path) = std::env::var_os(FAKE_TUI_BIN_ENV) {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current test executable");
    let mut dir = exe
        .parent()
        .expect("test executable directory")
        .to_path_buf();
    if dir.ends_with("deps") {
        dir.pop();
    }
    let candidate = dir.join("fake-tui");
    assert!(
        candidate.is_file(),
        "fake-tui is not built at {}: run `cargo test --workspace` or \
         `cargo build -p aswap-testkit --bin fake-tui`, or set {FAKE_TUI_BIN_ENV}",
        candidate.display()
    );
    candidate
}
