//! `fake-tui`: a scripted stand-in for any provider TUI in tests.
//! See `aswap_testkit::fake_tui` for the environment and
//! `aswap_testkit::scenario` for the scenario format.

fn main() {
    let args = std::env::args().skip(1).collect();
    std::process::exit(aswap_testkit::fake_tui::main_with_args(args));
}
