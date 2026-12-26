use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub struct LintViolation {
    pub file: String,
    pub line: usize,
    pub rule: String,
    pub message: String,
}

/// Token opacity lint:
/// Fails any substring, split, parse, order, or range comparison of snapshot_generation
/// anywhere in A's fence. Equality (==, !=) is the only permitted operation.
pub fn lint_token_opacity(file: &str, content: &str) -> Result<(), Vec<LintViolation>> {
    let mut violations = Vec::new();

    for (line_idx, line) in content.lines().enumerate() {
        let line_num = line_idx + 1;
        let trimmed = line.trim();

        // Skip comments
        if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
            continue;
        }

        if line.contains("snapshot_generation") {
            // Check for forbidden operations on snapshot_generation

            // Substring / range: e.g. [..], .substring
            if line.contains(".substring(")
                || (line.contains("snapshot_generation")
                    && (line.contains("[..") || line.contains("..]")))
            {
                violations.push(LintViolation {
                    file: file.to_string(),
                    line: line_num,
                    rule: "token_opacity:substring_range".to_string(),
                    message: format!(
                        "substring or range slice on snapshot_generation is forbidden: {trimmed}"
                    ),
                });
            }

            // Split: e.g. .split(
            if line.contains(".split(") || line.contains(".split_whitespace(") {
                violations.push(LintViolation {
                    file: file.to_string(),
                    line: line_num,
                    rule: "token_opacity:split".to_string(),
                    message: format!("split on snapshot_generation is forbidden: {trimmed}"),
                });
            }

            // Parse: e.g. .parse::<
            if line.contains(".parse(") || line.contains(".parse::<") {
                violations.push(LintViolation {
                    file: file.to_string(),
                    line: line_num,
                    rule: "token_opacity:parse".to_string(),
                    message: format!("parse on snapshot_generation is forbidden: {trimmed}"),
                });
            }

            // Order comparison: <, >, <=, >= (excluding ==, !=, =>)
            for op in [" < ", " > ", " <= ", " >= "] {
                if line.contains(&format!("snapshot_generation{op}"))
                    || line.contains(&format!("{op}snapshot_generation"))
                    || line.contains(&format!("{op}*snapshot_generation"))
                {
                    violations.push(LintViolation {
                        file: file.to_string(),
                        line: line_num,
                        rule: "token_opacity:order".to_string(),
                        message: format!(
                            "order comparison ({op}) on snapshot_generation is forbidden: {trimmed}"
                        ),
                    });
                }
            }
        }
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

fn get_workspace_root() -> PathBuf {
    let manifest_dir = crate::test_helpers::manifest_dir();
    if manifest_dir.join("../../benchmarks").exists() {
        manifest_dir.join("../..").canonicalize().unwrap()
    } else {
        manifest_dir.canonicalize().unwrap()
    }
}

pub fn collect_fence_rust_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();

    // Audit the direct search-stage files and the shared search-state primitives.
    for relative_dir in [
        "crates/aft-tools/src/commands/semantic_search",
        "crates/aft-index/src/search_state",
    ] {
        let directory = root.join(relative_dir);
        if directory.is_dir() {
            for entry in fs::read_dir(&directory).expect("read_dir search source") {
                let entry = entry.expect("read_dir entry");
                let path = entry.path();
                if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    files.push(path);
                }
            }
        }
    }

    // Audit the shared plan table and query value types as well as command handlers.
    files.push(root.join("crates/aft-index/src/search_b2/plan_table.rs"));
    files.push(root.join("crates/aft-index/src/search_b2/contracts.rs"));

    // 2. Every crates/aft/tests/engine_*_test.rs
    let tests_dir = root.join("crates/aft/tests");
    if tests_dir.is_dir() {
        for entry in fs::read_dir(&tests_dir).expect("read_dir tests") {
            let entry = entry.expect("read_dir entry");
            let path = entry.path();
            if path.is_file() {
                let name = path.file_name().unwrap().to_string_lossy();
                if name.starts_with("engine_") && name.ends_with("_test.rs") {
                    files.push(path);
                }
            }
        }
    }

    files.sort();

    // Assert scanned set is non-empty
    assert!(!files.is_empty(), "scanned file set must not be empty");

    // Assert scanned set contains known files that must exist
    let file_names: Vec<String> = files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();

    for known in [
        "mod.rs",
        "comparator.rs",
        "evidence_descriptor.rs",
        "generation_token.rs",
        "plan_table.rs",
        "contracts.rs",
        "engine_comparator_test.rs",
        "engine_plan_table_test.rs",
    ] {
        assert!(
            file_names.contains(&known.to_string()),
            "scanned files must contain {known}, found: {file_names:?}"
        );
    }

    files
}

#[test]
fn test_token_opacity_lint_passes_on_slice_fence() {
    let root = get_workspace_root();
    let files = collect_fence_rust_files(&root);

    for file_path in files {
        // Read directly with no existence skip
        let content = fs::read_to_string(&file_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", file_path.display()));
        let file_str = file_path.display().to_string();
        if let Err(violations) = lint_token_opacity(&file_str, &content) {
            panic!(
                "Token opacity violations found in {}:\n{:#?}",
                file_str, violations
            );
        }
    }
}

#[test]
fn test_token_opacity_lint_mutation_red_forbidden_ops() {
    // 1. Split
    let split_op = "split";
    let split_snippet =
        format!("let parts = snapshot_generation.{split_op}(':').collect::<Vec<_>>();");
    let res = lint_token_opacity("test_split.rs", &split_snippet);
    assert!(res.is_err(), "split on snapshot_generation must fail lint");
    assert_eq!(res.unwrap_err()[0].rule, "token_opacity:split");

    // 2. Substring / range
    let slice_snippet = format!("let sub = &snapshot_generation[{}..8];", "");
    let res = lint_token_opacity("test_slice.rs", &slice_snippet);
    assert!(
        res.is_err(),
        "range slice on snapshot_generation must fail lint"
    );
    assert_eq!(res.unwrap_err()[0].rule, "token_opacity:substring_range");

    // 3. Parse
    let parse_op = "parse::<u64>";
    let parse_snippet = format!("let gen_num: u64 = snapshot_generation.{parse_op}().unwrap();");
    let res = lint_token_opacity("test_parse.rs", &parse_snippet);
    assert!(res.is_err(), "parse on snapshot_generation must fail lint");
    assert_eq!(res.unwrap_err()[0].rule, "token_opacity:parse");

    // 4. Order comparison
    let lt_op = "<";
    let order_snippet = format!("if snapshot_generation {lt_op} previous_generation {{ }}");
    let res = lint_token_opacity("test_order.rs", &order_snippet);
    assert!(
        res.is_err(),
        "order comparison on snapshot_generation must fail lint"
    );
    assert_eq!(res.unwrap_err()[0].rule, "token_opacity:order");

    // 5. Equality is permitted
    let eq_snippet = r#"
        if snapshot_generation == expected_generation {
            println!("matches");
        }
    "#;
    assert!(
        lint_token_opacity("test_eq.rs", eq_snippet).is_ok(),
        "equality on snapshot_generation must be permitted"
    );
}
