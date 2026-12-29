//! Guardrails for the core parity matrix in `docs/parity.md`.
//!
//! The matrix is human-readable, but every command ID, VS Code alias, and
//! settings key it references must stay aligned with the code so the roadmap
//! cannot silently drift from what bucode actually implements.

use std::collections::{BTreeMap, BTreeSet};

use bucode::model::commands::{self, COMMANDS};
use bucode::model::settings::SETTING_KEYS;

const PARITY: &str = include_str!("../docs/parity.md");

fn section<'a>(doc: &'a str, heading: &str, end_prefix: &str) -> &'a str {
    let start = doc
        .find(heading)
        .unwrap_or_else(|| panic!("parity.md missing heading {heading:?}"));
    let rest = &doc[start + heading.len()..];
    let end = rest.find(end_prefix).unwrap_or(rest.len());
    &rest[..end]
}

fn backticked(cell: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = cell;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            break;
        };
        out.push(&after[..end]);
        rest = &after[end + 1..];
    }
    out
}

fn table_rows(section: &str) -> impl Iterator<Item = Vec<&str>> {
    section.lines().filter_map(|line| {
        let line = line.trim();
        if !line.starts_with('|') || !line.ends_with('|') {
            return None;
        }
        let cells: Vec<&str> = line
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        if cells.first().is_some_and(|c| {
            c.starts_with("---") || *c == "Canonical key" || *c == "VS Code command IDs"
        }) {
            return None;
        }
        Some(cells)
    })
}

#[test]
fn command_catalog_matches_registry() {
    let section = section(PARITY, "### Core command catalog", "### VS Code command aliases");
    let mut documented = BTreeMap::new();
    for line in section.lines().filter(|line| line.starts_with("**")) {
        for token in backticked(line) {
            *documented.entry(token).or_insert(0usize) += 1;
        }
    }
    let duplicates: Vec<&str> = documented
        .iter()
        .filter(|(_, count)| **count > 1)
        .map(|(id, _)| *id)
        .collect();
    assert!(
        duplicates.is_empty(),
        "command catalog lists IDs more than once: {duplicates:?}"
    );
    let registry: BTreeSet<&str> = COMMANDS.iter().map(|c| c.id).collect();
    let documented_ids: BTreeSet<&str> = documented.keys().copied().collect();
    let missing: Vec<&str> = registry.difference(&documented_ids).copied().collect();
    let stale: Vec<&str> = documented_ids.difference(&registry).copied().collect();
    assert!(
        missing.is_empty(),
        "commands missing from docs/parity.md catalog: {missing:?}"
    );
    assert!(
        stale.is_empty(),
        "docs/parity.md catalog references unknown commands: {stale:?}"
    );
}

#[test]
fn documented_command_aliases_and_targets_exist() {
    let section = section(PARITY, "### VS Code command aliases", "### Command execution contracts");
    let mut count = 0usize;
    for cells in table_rows(section) {
        assert_eq!(cells.len(), 3, "unexpected alias row: {cells:?}");
        let aliases = backticked(cells[0]);
        let targets = backticked(cells[1]);
        assert_eq!(targets.len(), 1, "alias row must name one target: {cells:?}");
        let target = targets[0];
        assert!(
            commands::find(target).is_some(),
            "alias table target {target:?} is not in COMMANDS"
        );
        assert!(!aliases.is_empty(), "alias row has no aliases: {cells:?}");
        for alias in aliases {
            count += 1;
            assert_eq!(
                commands::canonical_command_id(alias),
                target,
                "alias {alias:?} should canonicalize to {target:?}"
            );
        }
    }
    assert!(count >= 50, "alias matrix unexpectedly small: {count}");
}

#[test]
fn settings_matrix_matches_parser_keys_and_aliases() {
    let section = section(PARITY, "## Settings", "## Keybindings");
    let mut documented: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for cells in table_rows(section) {
        if cells.len() != 5 {
            continue;
        }
        let keys = backticked(cells[0]);
        assert_eq!(keys.len(), 1, "settings row must have one canonical key: {cells:?}");
        let canonical = keys[0];
        let aliases = if cells[1].contains('—') || cells[1].trim().is_empty() {
            Vec::new()
        } else {
            backticked(cells[1])
        };
        assert!(
            documented.insert(canonical, aliases).is_none(),
            "duplicate settings row for {canonical:?}"
        );
    }

    let mut known: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut seen_spellings = BTreeSet::new();
    for &(canonical, group) in SETTING_KEYS {
        assert_eq!(
            group.first().copied(),
            Some(canonical),
            "SETTING_KEYS group for {canonical:?} must start with the canonical key"
        );
        for &spelling in group {
            assert!(
                seen_spellings.insert(spelling),
                "settings spelling {spelling:?} is defined more than once"
            );
        }
        known.insert(canonical, group[1..].iter().copied().collect());
    }

    let missing: Vec<&str> = known
        .keys()
        .filter(|key| !documented.contains_key(**key))
        .copied()
        .collect();
    assert!(
        missing.is_empty(),
        "settings keys missing from docs/parity.md: {missing:?}"
    );
    let stale: Vec<&str> = documented
        .keys()
        .filter(|key| !known.contains_key(**key))
        .copied()
        .collect();
    assert!(
        stale.is_empty(),
        "docs/parity.md references unknown settings keys: {stale:?}"
    );
    for (canonical, aliases) in &documented {
        let expected = &known[canonical];
        let actual: BTreeSet<&str> = aliases.iter().copied().collect();
        assert_eq!(
            &actual, expected,
            "aliases for {canonical:?} drifted from SETTING_KEYS"
        );
    }
}
