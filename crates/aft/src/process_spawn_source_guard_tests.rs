//! Normal-suite enforcement of the process-creation boundary, independent of Clippy.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use tree_sitter::{Node, Parser};

fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.byte_range()]
}

// Unknown cfg atoms may be enabled on another platform or by a feature. Only
// discard an item when its cfg is definitely false with `test` disabled.
fn production_cfg(expression: &str) -> Option<bool> {
    let expression = expression.trim();
    if matches!(
        expression,
        "test"
            | "feature=\"test-support\""
            | "feature=\"test-hooks\""
            | "feature=\"test-timing-hooks\""
            | "feature=\"secret-test-fake\""
    ) {
        return Some(false);
    }
    let Some((operator, arguments)) = expression.split_once('(') else {
        return None;
    };
    let Some(arguments) = arguments.strip_suffix(')') else {
        return None;
    };
    let mut depth = 0;
    let mut start = 0;
    let mut values = Vec::new();
    for (index, ch) in arguments.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                values.push(production_cfg(&arguments[start..index]));
                start = index + 1;
            }
            _ => {}
        }
    }
    if !arguments[start..].trim().is_empty() {
        values.push(production_cfg(&arguments[start..]));
    }
    match operator.trim() {
        "all" if values.contains(&Some(false)) => Some(false),
        "all" if values.iter().all(|value| *value == Some(true)) => Some(true),
        "any" if values.contains(&Some(true)) => Some(true),
        "any" if values.iter().all(|value| *value == Some(false)) => Some(false),
        "not" if values.len() == 1 => values[0].map(|value| !value),
        _ => None,
    }
}

fn test_only(attributes: &[String]) -> bool {
    attributes.iter().any(|attribute| {
        let compact: String = attribute.chars().filter(|ch| !ch.is_whitespace()).collect();
        compact == "#[test]"
            || compact == "#[tokio::test]"
            || compact.starts_with("#[tokio::test(")
            || compact
                .strip_prefix("#[cfg(")
                .and_then(|cfg| cfg.strip_suffix(")]").map(production_cfg))
                == Some(Some(false))
    })
}

fn production_nodes<'tree>(
    node: Node<'tree>,
    source: &str,
    module_dir: &Path,
    path_dir: &Path,
    nodes: &mut Vec<Node<'tree>>,
    modules: &mut Vec<PathBuf>,
) {
    let mut attributes = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if matches!(child.kind(), "line_comment" | "block_comment") {
            continue;
        }
        if child.kind() == "attribute_item" {
            attributes.push(text(child, source).to_owned());
            continue;
        }
        if child.kind() == "inner_attribute_item" {
            continue;
        }
        let attributes = std::mem::take(&mut attributes);
        if test_only(&attributes)
            || matches!(
                child.kind(),
                "string_literal" | "raw_string_literal" | "char_literal"
            )
        {
            continue;
        }
        nodes.push(child);
        if child.kind() == "mod_item" {
            let name = text(child.child_by_field_name("name").unwrap(), source);
            if let Some(body) = child.child_by_field_name("body") {
                let directory = module_dir.join(name);
                production_nodes(body, source, &directory, &directory, nodes, modules);
            } else {
                let explicit = attributes.iter().find_map(|attribute| {
                    let value = attribute.trim().strip_prefix("#[path")?;
                    let (_, value) = value.split_once('=')?;
                    let value = value.trim().strip_suffix(']')?.trim();
                    serde_json::from_str::<String>(value).ok()
                });
                let path = if let Some(explicit) = explicit {
                    path_dir.join(explicit)
                } else {
                    let file = module_dir.join(format!("{name}.rs"));
                    if file.exists() {
                        file
                    } else {
                        module_dir.join(name).join("mod.rs")
                    }
                };
                modules.push(path);
            }
        } else {
            production_nodes(child, source, module_dir, path_dir, nodes, modules);
        }
    }
}

fn command_type(value: &str, aliases: &BTreeSet<String>) -> bool {
    value
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .any(|word| aliases.contains(word))
}

fn command_receiver(
    node: Node<'_>,
    source: &str,
    aliases: &BTreeSet<String>,
    bindings: &BTreeSet<String>,
    factories: &BTreeSet<String>,
) -> bool {
    match node.kind() {
        "identifier" => bindings.contains(text(node, source)),
        "call_expression" => {
            let function = node.child_by_field_name("function").unwrap();
            if function.kind() == "field_expression" {
                let method = text(function.child_by_field_name("field").unwrap(), source);
                !matches!(method, "spawn" | "output" | "status")
                    && command_receiver(
                        function.child_by_field_name("value").unwrap(),
                        source,
                        aliases,
                        bindings,
                        factories,
                    )
            } else {
                let function = text(function, source);
                factories.contains(function.rsplit("::").next().unwrap_or(function))
                    || function.ends_with("effective_path::new_command")
                    || function == "new_command"
                    || function.strip_suffix("::new").is_some_and(|path| {
                        aliases.contains(path.rsplit("::").next().unwrap_or(path))
                    })
            }
        }
        "reference_expression" | "parenthesized_expression" | "try_expression" => node
            .named_child(0)
            .is_some_and(|inner| command_receiver(inner, source, aliases, bindings, factories)),
        _ => false,
    }
}

fn raw_launches(source: &str, nodes: &[Node<'_>]) -> BTreeMap<usize, &'static str> {
    // `Command` in some form, `new_command` and `spawn_command`, or libc: every
    // rule below but the argument-free `.spawn()` needs one of them.
    if !source.contains("ommand") && !source.contains("libc") && !source.contains("spawn") {
        return BTreeMap::new();
    }
    let mut aliases = BTreeSet::from(["Command".to_owned()]);
    for node in nodes.iter().filter(|node| node.kind() == "use_as_clause") {
        let words: Vec<_> = text(*node, source).split_whitespace().collect();
        if words.len() == 3 && words[0].rsplit("::").next() == Some("Command") && words[1] == "as" {
            aliases.insert(words[2].to_owned());
        }
    }
    let factories = nodes
        .iter()
        .filter(|node| node.kind() == "function_item")
        .filter_map(|node| {
            let result = node.child_by_field_name("return_type")?;
            command_type(text(result, source), &aliases)
                .then(|| text(node.child_by_field_name("name").unwrap(), source).to_owned())
        })
        .collect();
    let mut bindings = BTreeSet::new();
    let patterns: Vec<_> = nodes
        .iter()
        .filter(|node| node.child_by_field_name("pattern").is_some())
        .map(|node| {
            let typed = node
                .child_by_field_name("type")
                .is_some_and(|kind| command_type(text(kind, source), &aliases));
            (node, typed)
        })
        .collect();
    loop {
        let before = bindings.len();
        for (node, typed) in &patterns {
            let initialized = node.kind() == "let_declaration"
                && node.child_by_field_name("value").is_some_and(|value| {
                    command_receiver(value, source, &aliases, &bindings, &factories)
                });
            if *typed || initialized {
                if let Some(pattern) = node.child_by_field_name("pattern") {
                    let name = text(pattern, source).trim_start_matches("mut ").trim();
                    if name.chars().all(|ch| ch.is_alphanumeric() || ch == '_') {
                        bindings.insert(name.to_owned());
                    }
                }
            }
        }
        if before == bindings.len() {
            break;
        }
    }
    let mut found = BTreeMap::new();
    for node in nodes.iter().filter(|node| node.kind() == "call_expression") {
        let Some(function) = node.child_by_field_name("function") else {
            continue;
        };
        if function.kind() == "field_expression" {
            let field = function.child_by_field_name("field").unwrap();
            if matches!(text(field, source), "status" | "output")
                && command_receiver(
                    function.child_by_field_name("value").unwrap(),
                    source,
                    &aliases,
                    &bindings,
                    &factories,
                )
            {
                found.insert(
                    field.start_byte(),
                    if text(field, source) == "status" {
                        "Command::status"
                    } else {
                        "Command::output"
                    },
                );
            }
        }
    }
    // Leaf tokens also cover raw calls inside macro token trees. A zero-argument
    // spawn is a process API, unlike thread/task spawns with a closure or future
    // argument. Output/status only count on Command receivers; unrelated values
    // can expose accessors with the same names.
    let tokens: Vec<_> = nodes
        .iter()
        .copied()
        .filter(|node| node.child_count() == 0)
        .collect();
    let ffi = ["posix_spawn", "posix_spawnp", "fork", "vfork"];
    for (index, node) in tokens.iter().enumerate() {
        let name = text(*node, source).trim_start_matches("r#");
        let previous = index.checked_sub(1).map(|i| text(tokens[i], source));
        let empty_call = tokens
            .get(index + 1)
            .is_some_and(|node| text(*node, source) == "(")
            && tokens
                .get(index + 2)
                .is_some_and(|node| text(*node, source) == ")");
        if previous == Some(".") && name == "spawn" && empty_call {
            found.insert(node.start_byte(), "Command::spawn");
        }
        if previous == Some("::")
            && matches!(name, "spawn" | "output" | "status")
            && index >= 2
            && aliases.contains(text(tokens[index - 2], source))
        {
            found.insert(node.start_byte(), "Command launch reference");
        }
        if matches!(previous, Some(".") | Some("::")) && name == "spawn_command" {
            found.insert(node.start_byte(), "PTY spawn_command");
        }
        if ffi.contains(&name)
            && previous == Some("::")
            && index >= 2
            && text(tokens[index - 2], source) == "libc"
        {
            found.insert(node.start_byte(), "libc process launch");
        }
        if previous == Some(".") && matches!(name, "status" | "output") {
            let start = tokens[..index]
                .iter()
                .rposition(|node| matches!(text(*node, source), ";" | "{" | "}"))
                .map_or(0, |i| i + 1);
            if tokens[start..index].windows(3).any(|window| {
                aliases.contains(text(window[0], source))
                    && text(window[1], source) == "::"
                    && text(window[2], source) == "new"
            }) {
                found.insert(
                    node.start_byte(),
                    if name == "status" {
                        "Command::status"
                    } else {
                        "Command::output"
                    },
                );
            }
        }
    }
    for node in nodes.iter().filter(|node| node.kind() == "use_declaration") {
        let words: Vec<_> = text(*node, source)
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .collect();
        if words.contains(&"libc") && words.iter().any(|word| ffi.contains(word)) {
            found.insert(node.start_byte(), "libc launch import");
        }
    }
    found
}

fn scan_sources(root: &Path) -> (usize, Vec<String>) {
    let root = root.canonicalize().unwrap();
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .unwrap();
    let mut pending: Vec<_> = [
        root.join("lib.rs"),
        root.join("main.rs"),
        root.join("aft_pipe.rs"),
        root.join("start_modules.rs"),
    ]
    .into_iter()
    .filter(|path| path.is_file())
    .collect();
    let mut visited = BTreeSet::new();
    let mut checked = 0;
    let mut violations = Vec::new();
    while let Some(path) = pending.pop() {
        let path = path
            .canonicalize()
            .unwrap_or_else(|error| panic!("cannot inspect {}: {error}", path.display()));
        if !visited.insert(path.clone()) {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy();
        if path == root.join("process_spawn.rs")
            || name == "tests.rs"
            || name.ends_with("_tests.rs")
            || name.ends_with("_test.rs")
            || path.components().any(|part| part.as_os_str() == "tests")
        {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        let tree = parser.parse(&source, None).unwrap();
        assert!(
            !tree.root_node().has_error(),
            "Rust source guard cannot parse {}",
            path.display()
        );
        let mut cursor = tree.root_node().walk();
        let inner: Vec<_> = tree
            .root_node()
            .named_children(&mut cursor)
            .filter(|node| node.kind() == "inner_attribute_item")
            .map(|node| text(node, &source).replace("#![", "#["))
            .collect();
        if test_only(&inner) {
            continue;
        }
        checked += 1;
        let parent = path.parent().unwrap();
        let module_dir = if matches!(
            name.as_ref(),
            "lib.rs" | "main.rs" | "aft_pipe.rs" | "start_modules.rs" | "mod.rs"
        ) {
            parent.to_path_buf()
        } else {
            parent.join(path.file_stem().unwrap())
        };
        let mut nodes = Vec::new();
        production_nodes(
            tree.root_node(),
            &source,
            &module_dir,
            parent,
            &mut nodes,
            &mut pending,
        );
        let display_root = if root.ends_with("src") {
            root.parent().and_then(Path::parent).unwrap_or(&root)
        } else {
            &root
        };
        let relative = path
            .strip_prefix(display_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        for (offset, reason) in raw_launches(&source, &nodes) {
            let line = source[..offset]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count()
                + 1;
            violations.push(format!("{relative}:{line}: {reason}; use process_spawn"));
        }
    }
    violations.sort();
    (checked, violations)
}

fn assert_guard(root: &Path) {
    let (files, violations) = scan_sources(root);
    assert!(files > 0, "process source guard scanned no files");
    assert!(
        violations.is_empty(),
        "unlocked process launches ({}):\n{}",
        violations.len(),
        violations.join("\n")
    );
    eprintln!("process source guard checked {files} Rust source files");
}

#[test]
fn process_spawn_source_guard_production_launches_use_the_boundary() {
    let crates = aft_base::test_support::manifest_dir().parent().unwrap();
    for package in [
        "aft",
        "aft-base",
        "aft-db",
        "aft-edit",
        "aft-engine",
        "aft-github",
        "aft-index",
        "aft-inspect",
        "aft-parse",
        "aft-shell",
        "aft-subc",
        "aft-tools",
    ] {
        assert_guard(&crates.join(package).join("src"));
    }
    // An additional tree can exercise the same guard against a historical
    // checkout without ever bypassing validation of the current production tree.
    if let Some(extra) = std::env::var_os("AFT_TEST_PROCESS_SPAWN_GUARD_EXTRA_ROOT") {
        assert_guard(Path::new(&extra));
    }
}

fn fixture_launches(source: &str) -> Vec<usize> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .unwrap();
    let tree = parser.parse(source, None).unwrap();
    assert!(!tree.root_node().has_error());
    let mut nodes = Vec::new();
    production_nodes(
        tree.root_node(),
        source,
        Path::new("src"),
        Path::new("src"),
        &mut nodes,
        &mut Vec::new(),
    );
    raw_launches(source, &nodes)
        .keys()
        .map(|offset| {
            source[..*offset]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count()
                + 1
        })
        .collect()
}

#[test]
fn process_spawn_source_guard_recognizes_process_apis_and_aliases() {
    let source = r#"use std::process::Command as C;
use tokio::process::Command as AsyncCommand;
fn build() -> std::process::Command { C::new("child") }
fn run(cmd: &mut C) {
    C::new("child").arg("arg").spawn();
    let mut owned = AsyncCommand::new("child");
    owned.output().await;
    owned.status().await;
    cmd.status();
    build().status();
    C::spawn(cmd);
    C::output(cmd);
    C::status(cmd);
    slave.spawn_command(builder);
    portable_pty::SlavePty::spawn_command(slave, builder);
    libc::posix_spawn(pid, path, actions, attrs, argv, env);
    libc::posix_spawnp(pid, path, actions, attrs, argv, env);
    libc::fork();
    libc::vfork();
}
macro_rules! launch { () => { Command::new("child").spawn() }; }
macro_rules! status { () => { Command::new("child").status() }; }
fn effective_path_command() { crate::effective_path::new_command("git").build().output(); }
"#;
    assert_eq!(
        fixture_launches(source),
        vec![5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 21, 22, 23]
    );
    assert_eq!(
        fixture_launches("use libc::{fork as launch}; fn run() { launch(); }"),
        vec![1]
    );
}

#[test]
fn process_spawn_source_guard_requires_boundary_for_tokio_commands() {
    let source = r#"use tokio::process::Command;
fn run() {
    let mut command = Command::new("child");
    crate::process_spawn::spawn_tokio(&mut command);
    command.spawn();
    tokio::process::Command::new("child").spawn();
}
"#;
    assert_eq!(fixture_launches(source), vec![5, 6]);
}

#[test]
fn process_spawn_source_guard_excludes_tests_and_nonprocess_apis() {
    let source = r##"#[cfg(test)]
// Attributes still apply across intervening comments.
mod tests { fn fixture() { Command::new("child").spawn(); } }
#[cfg(all(unix, test))]
fn helper() { libc::fork(); }
#[test]
fn fixture() { Command::new("child").output(); }
#[tokio::test]
async fn asynchronous_fixture() { Command::new("child").status().await; }
fn production() {
    let literal = "Command::new(\"child\").spawn()";
    let raw = r#"libc::fork(); slave.spawn_command(builder)"#;
    // Command::new("child").output();
    /* libc::posix_spawn(pid, path, actions, attrs, argv, env); */
    response.status().is_success();
    client.status().await;
    std::thread::spawn(|| {});
    std::thread::Builder::new().spawn(|| {});
    runtime.spawn(async {});
    command.spawn_locked();
}
#[cfg(target_os = "windows")]
fn windows_production() { Command::new("child").status(); }
#[cfg(any(test, feature = "optional"))]
fn feature_production() { Command::new("child").spawn(); }
fn probe_read(probe: &OutputProbe<'_>) { probe.output(); }
"##;
    assert_eq!(fixture_launches(source), vec![23, 25]);
}

#[test]
fn process_spawn_source_guard_follows_production_module_paths() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("lib.rs"), "#[cfg(test)] mod fixture;\n#[cfg(target_os = \"macos\")]\n#[path = \"platform.rs\"] mod platform;\nmod process_spawn;\n").unwrap();
    std::fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(root.join("fixture.rs"), "fn fixture() { libc::fork(); }\n").unwrap();
    std::fs::write(
        root.join("process_spawn.rs"),
        "fn allowed() { Command::new(\"child\").spawn(); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("platform.rs"),
        "fn launch() {\n Command::new(\"child\").spawn();\n}\n",
    )
    .unwrap();
    let (_, violations) = scan_sources(root);
    assert_eq!(
        violations,
        vec!["platform.rs:2: Command::spawn; use process_spawn"]
    );
}
