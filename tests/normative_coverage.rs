//! Checks that every statement of "Appendix B. Mandatory normative statements" has a test.
//!
//! A statement `[MQTT-3.1.2-22]` is covered by a function named `mqtt_3_1_2_22_<description>`
//! in any file of the `tests/` directory.

use std::collections::BTreeSet;
use std::path::Path;

const SPEC: &str = include_str!("../docs/mqtt-v3.1.1-os.md");

/// Normalizes a statement id like `MQTT-3.1.2-22` to the test prefix `mqtt_3_1_2_22_`.
fn normalize(id: &str) -> String {
    let mut out: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();

    out.push('_');
    out
}

/// Extracts the statement ids from the first column of the Appendix B table.
fn appendix_b_ids() -> Vec<String> {
    let start = SPEC
        .find("# Mandatory normative statements")
        .expect("Appendix B heading");
    let end = SPEC[start..]
        .find("# Revision history")
        .map(|e| start + e)
        .expect("Revision history heading");

    SPEC[start..end]
        .lines()
        .filter_map(|line| {
            let cell = line.split('|').nth(1)?.trim();
            let id = cell.strip_prefix("\\[")?.strip_suffix("\\]")?;

            id.starts_with("MQTT-").then(|| id.to_string())
        })
        .collect()
}

fn test_sources() -> String {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");

    let mut sources = String::new();
    for entry in std::fs::read_dir(dir).expect("read tests dir") {
        let path = entry.expect("dir entry").path();

        if path.extension().is_some_and(|ext| ext == "rs") {
            sources.push_str(&std::fs::read_to_string(&path).expect("read test file"));
            sources.push('\n');
        }
    }

    sources
}

#[test]
fn appendix_b_has_all_statements() {
    let ids = appendix_b_ids();

    // Sanity check on the parsing: the table has 141 rows.
    assert_eq!(ids.len(), 141, "unexpected number of statements: {ids:?}");

    let unique: BTreeSet<_> = ids.iter().map(|id| normalize(id)).collect();
    assert_eq!(unique.len(), ids.len(), "duplicated statement ids");
}

#[test]
fn every_normative_statement_has_a_test() {
    let sources = test_sources();

    let missing: Vec<_> = appendix_b_ids()
        .into_iter()
        .filter(|id| !sources.contains(&format!("fn {}", normalize(id))))
        .collect();

    assert!(
        missing.is_empty(),
        "{} normative statements have no test: {missing:#?}",
        missing.len()
    );
}
