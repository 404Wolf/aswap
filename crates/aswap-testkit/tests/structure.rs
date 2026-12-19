//! Structure guards: provider names only in the kinds crate, no Rust file
//! over 1000 lines. Warn-only until P11 (`guards::MODE`).

use aswap_testkit::guards::{self, MAX_LINES, Rule};
use std::path::Path;

#[test]
fn workspace_structure() {
    // Prints the report; fails only once MODE is Enforce.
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
    assert!(report.contains("2 file(s) name a provider"));
    assert!(report.contains("1 file(s) over 1000 lines"));
}
