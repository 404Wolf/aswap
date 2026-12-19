//! Structure guards: provider names only in the kinds crate, no Rust file
//! over 1000 lines. Enforced everywhere except the legacy `crates/aswap`,
//! which is warn-only until P11 (`guards::MODE`).

use aswap_testkit::guards::{self, MAX_LINES, Mode, Rule};
use std::path::Path;

#[test]
fn workspace_structure() {
    // Prints the report; fails on any violation outside the legacy crate,
    // and on legacy ones too once MODE is Enforce.
    guards::check_workspace();
}

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn guard_finds_violations_in_a_synthetic_tree() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    // Built at runtime so this file names no provider.
    let name = guards::provider_names()[0];
    let mut capitalised = name.to_owned();
    capitalised[..1].make_ascii_uppercase();

    write(root, "crates/clean/src/lib.rs", "pub fn neutral() {}\n");
    write(
        root,
        "crates/dirty/src/lib.rs",
        &format!("// ok\nstruct {capitalised}Usage;\nuse {name}::x;\n"),
    );
    write(
        root,
        "crates/dirty/Cargo.toml",
        &format!("description = \"{name}\"\n"),
    );
    write(
        root,
        "crates/aswap-kinds/src/lib.rs",
        &format!("mod {name};\n"),
    );
    write(
        root,
        "crates/dirty/tests/data/screen.txt",
        &format!("{name}\n"),
    );
    write(
        root,
        "crates/dirty/target/debug/gen.rs",
        &format!("{name}\n"),
    );
    write(
        root,
        "crates/dirty/src/data.toml",
        &format!("[x]\nname = \"{capitalised}3\"\n"),
    );
    write(root, "crates/dirty/README.md", "neutral\n");
    // A test-data name under src/ is not test data.
    write(
        root,
        "crates/dirty/src/fixtures/x.toml",
        &format!("{name}\n"),
    );
    write(
        root,
        "crates/dirty/tests/goldens/a.screen",
        &format!("{name}\n"),
    );
    write(root, "crates/long/src/big.rs", &"x\n".repeat(MAX_LINES + 1));
    write(root, "crates/long/src/fits.rs", &"x\n".repeat(MAX_LINES));

    let found = guards::scan(root).unwrap();
    let summary: Vec<(Rule, String, usize, usize)> = found
        .iter()
        .map(|v| (v.rule, v.path.display().to_string(), v.line, v.count))
        .collect();
    assert_eq!(
        summary,
        vec![
            (Rule::ProviderName, "crates/dirty/Cargo.toml".into(), 1, 1),
            (
                Rule::ProviderName,
                "crates/dirty/src/data.toml".into(),
                2,
                1
            ),
            (
                Rule::ProviderName,
                "crates/dirty/src/fixtures/x.toml".into(),
                1,
                1
            ),
            (Rule::ProviderName, "crates/dirty/src/lib.rs".into(), 2, 2),
            (
                Rule::FileTooLong,
                "crates/long/src/big.rs".into(),
                MAX_LINES + 1,
                1
            ),
        ]
    );
    let report = guards::report(&found);
    assert!(report.contains("4 file(s) name a provider"));
    assert!(report.contains("1 file(s) over 1000 lines"));
}

#[test]
fn only_the_legacy_crate_is_warn_only() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let name = guards::provider_names()[0];
    write(root, "crates/aswap/src/lib.rs", &format!("use {name};\n"));
    write(
        root,
        "crates/aswap/src/big.rs",
        &"x\n".repeat(MAX_LINES + 1),
    );
    write(
        root,
        "crates/aswap-core/src/lib.rs",
        &format!("use {name};\n"),
    );
    write(
        root,
        "crates/aswapd/src/big.rs",
        &"x\n".repeat(MAX_LINES + 1),
    );

    let found = guards::scan(root).unwrap();
    assert_eq!(found.len(), 4);
    let failing = |mode| -> Vec<String> {
        found
            .iter()
            .filter(|v| guards::fails(v, mode))
            .map(|v| v.path.display().to_string())
            .collect()
    };
    assert_eq!(
        failing(Mode::Warn),
        vec!["crates/aswap-core/src/lib.rs", "crates/aswapd/src/big.rs"]
    );
    assert_eq!(failing(Mode::Enforce).len(), 4);
    let report = guards::report(&found);
    assert!(report.contains("FAIL provider-name crates/aswap-core/src/lib.rs:1"));
    if guards::MODE == Mode::Warn {
        assert!(report.contains("warn provider-name crates/aswap/src/lib.rs:1"));
    }
}
