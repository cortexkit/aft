pub use aft_shell::bash_rewrite::catalog::*;
use std::collections::BTreeSet;
use std::fs;
#[cfg(not(test))]
use std::path::PathBuf;

#[cfg(not(test))]
fn manifest_dir() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .expect("CARGO_MANIFEST_DIR must be set at runtime by Cargo or nextest")
}

pub fn baseline_source_resolves(source: &str) -> bool {
    let Some((file, symbol)) = source.split_once("::") else {
        return false;
    };
    if file.is_empty() || symbol.is_empty() || symbol.contains("::") {
        return false;
    }
    // Only tests comparing rewritten commands with native Bash validate source
    // locations; shipped rewrite dispatch does not. Relocated unit tests must
    // inspect the consumer's source files.
    #[cfg(test)]
    let manifest_dir = crate::test_support::manifest_dir();
    #[cfg(not(test))]
    let manifest_dir = manifest_dir();
    // Catalog paths are package-relative. Handler sources stay in the upper
    // package, while the rewrite rules move with this catalog.
    let package = if file.starts_with("src/commands/") {
        "aft-tools"
    } else {
        "aft-shell"
    };
    let path = manifest_dir.join("..").join(package).join(file);
    path.is_file()
        && fs::read_to_string(path)
            .ok()
            .is_some_and(|source| source.contains(symbol))
}

pub fn validate_catalog() -> Result<(), String> {
    validate_rule_coverage(rule_inventory())?;
    for class in DECISION_CLASSES {
        if !baseline_source_resolves(class.baseline_source) {
            return Err(format!(
                "decision class {} has unresolved baseline source {}",
                class.id, class.baseline_source
            ));
        }
    }
    Ok(())
}

fn validate_rule_coverage(rules: impl Iterator<Item = &'static str>) -> Result<(), String> {
    let mut production = BTreeSet::new();
    for rule in rules {
        if !production.insert(rule) {
            return Err(format!("duplicate production rewrite rule {rule}"));
        }
    }
    let decisions = DECISION_CLASSES.iter().map(|class| class.rule_id).collect();
    for (inventory, ids) in [
        ("decision class", decisions),
        (
            "accept branch",
            BRANCH_INVENTORY
                .iter()
                .filter(|branch| branch.role == ControlRole::Accept)
                .filter_map(|branch| branch.rule_id)
                .collect(),
        ),
        (
            "decline branch",
            BRANCH_INVENTORY
                .iter()
                .filter(|branch| branch.role == ControlRole::Decline)
                .filter_map(|branch| branch.rule_id)
                .collect(),
        ),
    ] {
        if production != ids {
            return Err(format!(
                "{inventory} inventory differs from production rules: missing {:?}, unknown {:?}",
                production.difference(&ids).collect::<Vec<_>>(),
                ids.difference(&production).collect::<Vec<_>>(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_sources_and_production_rules_are_closed() {
        validate_catalog().expect("catalog sources resolve");
        let error = validate_rule_coverage(rule_inventory().chain(["new_rule"]))
            .expect_err("an executable rule with no fixture inventory must fail closure");
        assert!(error.contains("missing [\"new_rule\"]"), "{error}");
    }
}
