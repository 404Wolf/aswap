//! Golden screens for every registered kind (spec section 14): each parser
//! a manifest names has goldens, each golden parses to its expectation at
//! every size, every outcome is covered, and no golden is orphaned.
mod support;

use aswap_kinds::registry;
use support::{LIMIT_OUTCOMES, Role, USAGE_OUTCOMES, check_parser, parsers, screens_dir};

#[test]
fn every_parser_matches_its_goldens_and_covers_every_outcome() {
    let mut failures = Vec::new();
    for kind in registry().iter() {
        for (parser, role) in parsers(kind) {
            let covered = check_parser(kind, &parser, role, &mut failures);
            let required: &[&str] = match role {
                Role::Usage => &USAGE_OUTCOMES,
                Role::Limit => &LIMIT_OUTCOMES,
            };
            for outcome in required {
                if !covered.contains(outcome) {
                    failures.push(format!(
                        "{}/{parser}: no golden for outcome {outcome}",
                        kind.manifest().kind.id
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn every_golden_directory_belongs_to_a_registered_parser() {
    let Ok(kinds) = std::fs::read_dir(screens_dir()) else {
        return;
    };
    for kind_dir in kinds {
        let kind_dir = kind_dir.unwrap().path();
        let id = kind_dir.file_name().unwrap().to_string_lossy().into_owned();
        let kind = registry()
            .iter()
            .find(|k| k.manifest().kind.id.as_str() == id)
            .unwrap_or_else(|| panic!("goldens for unregistered kind {id}"));
        let names: Vec<String> = parsers(kind).into_iter().map(|(p, _)| p).collect();
        for parser_dir in std::fs::read_dir(&kind_dir).unwrap() {
            let parser = parser_dir
                .unwrap()
                .file_name()
                .to_string_lossy()
                .into_owned();
            assert!(
                names.contains(&parser),
                "{id}/{parser}: no such parser in the manifest"
            );
        }
    }
}
