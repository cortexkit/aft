//! Best-effort literal write targets for the runon preflight, not a shell sandbox.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use tree_sitter::Node;

use super::{
    readability::bare_comparison_word,
    scan::{
        walk_write_commands,
        write_cwd::{expand_word, variable_name},
    },
};

mod coverage;
pub(crate) use coverage::complete_write_paths;

#[derive(Clone, Copy)]
enum Shape {
    Tee,
    InPlace,
    Destination,
    Remove,
    Touch,
    Patch,
    Git,
    Formatter,
    Interpreter,
}

pub(crate) struct LiteralWriteTarget {
    pub path: PathBuf,
    pub allows_returned_descendants: bool,
    /// Whether the command creates the file when it doesn't exist. Editing a
    /// file in place, moving and removing need an existing file.
    pub creates: bool,
}

// All command-shape classification lives here. Commands not listed, and
// operands whose path can't be known before the job runs (for example `$VAR`),
// are allowed; the build server is expected to make tracked files read-only
// during a job, which catches what this check can't see.
const SHAPES: &[(&str, Shape)] = &[
    ("tee", Shape::Tee),
    ("sed", Shape::InPlace),
    ("perl", Shape::InPlace),
    ("ruby", Shape::InPlace),
    ("cp", Shape::Destination),
    ("mv", Shape::Destination),
    ("install", Shape::Destination),
    ("ln", Shape::Destination),
    ("rm", Shape::Remove),
    ("unlink", Shape::Remove),
    ("truncate", Shape::Remove),
    ("touch", Shape::Touch),
    ("patch", Shape::Patch),
    ("git", Shape::Git),
    ("cargo", Shape::Formatter),
    ("rustfmt", Shape::Formatter),
    ("prettier", Shape::Formatter),
    ("biome", Shape::Formatter),
    ("gofmt", Shape::Formatter),
    ("black", Shape::Formatter),
    ("ruff", Shape::Formatter),
    ("python", Shape::Interpreter),
    ("python3", Shape::Interpreter),
    ("node", Shape::Interpreter),
];

fn shape(program: &str) -> Option<Shape> {
    SHAPES
        .iter()
        .find(|(name, _)| *name == program)
        .map(|(_, shape)| *shape)
}

fn literal(raw: &str) -> Option<String> {
    shell_word(raw, &HashMap::new())
}

fn shell_word(raw: &str, bindings: &HashMap<&str, String>) -> Option<String> {
    expand_word(raw, |name| bindings.get(name).map(String::as_str))
}

/// A redirect target with each backslash escape outside quotes rewritten as
/// the quoted character, so `a\ b` reads as `a' 'b`, and a line continuation
/// removed. A build server runs the line with bash whatever this computer is,
/// so a backslash outside quotes is always an escape. Escapes inside double quotes are left for
/// [`shell_word`] to refuse.
fn escapes_as_quotes(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut quote = None;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (None, '\\') => match chars.next()? {
                '\n' => {}
                '\'' => out.push_str("\"'\""),
                escaped => {
                    out.push('\'');
                    out.push(escaped);
                    out.push('\'');
                }
            },
            (None, '\'' | '"') => {
                quote = Some(ch);
                out.push(ch);
            }
            (Some(open), close) if open == close => {
                quote = None;
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    Some(out)
}

fn preceding_bindings<'a>(source: &'a str, mut node: Node<'_>) -> HashMap<&'a str, String> {
    let mut bindings = HashMap::new();
    while let Some(parent) = node.parent().filter(|p| p.kind() == "redirected_statement") {
        node = parent;
    }
    if node.parent().is_none_or(|p| p.kind() != "program") {
        return bindings;
    }

    // Look back only through consecutive standalone assignments. A command,
    // conditional, or background job does not prove a later variable value.
    while let Some(previous) = node.prev_named_sibling() {
        let separator = source[previous.end_byte()..node.start_byte()].trim();
        if (separator != ";" && !separator.is_empty())
            || !matches!(
                previous.kind(),
                "variable_assignment" | "variable_assignments"
            )
        {
            break;
        }
        let mut cursor = previous.walk();
        let assignments = if previous.kind() == "variable_assignments" {
            previous.named_children(&mut cursor).collect::<Vec<_>>()
        } else {
            vec![previous]
        };
        for assignment in assignments.into_iter().rev() {
            let raw = &source[assignment.byte_range()];
            let Some((name, raw_value)) = raw.split_once('=') else {
                return bindings;
            };
            // Restrict values to plain path text so expansion cannot introduce
            // word splitting, globbing, or another expansion.
            let value = literal(raw_value).filter(|value| {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/._-+:".contains(&b))
            });
            let Some(value) = value.filter(|_| variable_name(name)) else {
                return bindings;
            };
            bindings.entry(name).or_insert(value);
        }
        node = previous;
    }
    bindings
}

fn shell_words<'a, 'tree>(
    source: &'a str,
    nodes: impl Iterator<Item = Node<'tree>>,
) -> Vec<&'a str> {
    let mut spans: Vec<Range<usize>> = Vec::new();
    for node in nodes {
        let span = node.byte_range();
        // The grammar can emit adjacent pieces of one shell word as separate
        // children. Test the entire word so an unknown prefix cannot be lost.
        if let Some(last) = spans.last_mut().filter(|last| {
            source[last.end..span.start]
                .split("\\\n")
                .all(str::is_empty)
        }) {
            last.end = span.end;
        } else {
            spans.push(span);
        }
    }
    spans.into_iter().map(|span| &source[span]).collect()
}

fn resolve(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if text.is_empty() || text == "-" || text.starts_with("/dev/") {
        return None;
    }
    let path = Path::new(text);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd?.join(path)
    };
    Some(crate::system_temp::resolve_as_bash(&path))
}

fn operands<'a>(args: &'a [String], takes_value: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut skip = false;
    let mut options = true;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if options && arg == "--" {
            options = false;
            continue;
        }
        if options && arg.starts_with('-') {
            skip = takes_value.contains(&arg.as_str());
        } else {
            out.push(arg.as_str());
        }
    }
    out
}

fn redirected(
    source: &str,
    node: Node<'_>,
    bindings: &HashMap<&str, String>,
    out: &mut Vec<String>,
) {
    if node.kind() == "file_redirect" {
        if let Some((operator, Some(word))) = file_redirect_parts(source, node) {
            let target = escapes_as_quotes(word).and_then(|word| shell_word(&word, bindings));
            if let Some(path) =
                target.filter(|path| redirect_writes(operator, Some(path)) == Some(true))
            {
                out.push(path);
            }
        }
        return;
    }
    // Heredoc bodies are code/data, never shell redirect destinations, but a
    // file redirect written after the opener applies to the command.
    if node.kind() == "heredoc_redirect" {
        let mut cursor = node.walk();
        for redirect in node.children_by_field_name("redirect", &mut cursor) {
            redirected(source, redirect, bindings, out);
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() != "command" {
            redirected(source, child, bindings, out);
        }
    }
}

fn file_redirect_parts<'a>(
    source: &'a str,
    node: Node<'_>,
) -> Option<(&'static str, Option<&'a str>)> {
    let mut cursor = node.walk();
    let operator = node.children(&mut cursor).find(|child| !child.is_named())?;
    // Only the first word is the target; later words are arguments.
    let words = shell_words(
        source,
        node.children_by_field_name("destination", &mut cursor),
    );
    Some((operator.kind(), words.first().copied()))
}

fn redirect_writes(operator: &str, target: Option<&str>) -> Option<bool> {
    match operator {
        ">" | ">>" | "&>" | "&>>" | ">|" => Some(true),
        "<" | "<&" | ">&-" | "<&-" => Some(false),
        // `>& file` sends both output streams to a file, but `>& 2`, `>&2-`
        // and `>&-` copy, move or close a descriptor.
        ">&" => target.map(|word| {
            let digits = word.strip_suffix('-').unwrap_or(word);
            word != "-" && (digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()))
        }),
        _ => None,
    }
}

fn heredoc(source: &str, node: Node<'_>) -> Option<String> {
    if node.kind() == "heredoc_body" {
        return Some(node.utf8_text(source.as_bytes()).ok()?.to_string());
    }
    let mut cursor = node.walk();
    let body = node
        .named_children(&mut cursor)
        .find_map(|child| heredoc(source, child));
    body
}

fn patch_redirect(source: &str, node: Node<'_>) -> Option<String> {
    if node.kind() == "file_redirect" {
        let mut cursor = node.walk();
        if node.children(&mut cursor).any(|child| child.kind() == "<") {
            return node
                .child_by_field_name("destination")
                .and_then(|child| literal(child.utf8_text(source.as_bytes()).ok()?));
        }
        return None;
    }
    let mut cursor = node.walk();
    let path = node
        .named_children(&mut cursor)
        .find_map(|child| patch_redirect(source, child));
    path
}

fn patch_paths(text: &str, strip: usize) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let path = line
                .strip_prefix("+++ ")
                .or_else(|| line.strip_prefix("--- "))?;
            let path = path.split('\t').next()?;
            if path == "/dev/null" || path.contains(char::is_whitespace) {
                return None;
            }
            let path = literal(path)?;
            let parts: Vec<_> = Path::new(&path).components().skip(strip).collect();
            (!parts.is_empty()).then(|| {
                parts
                    .iter()
                    .collect::<PathBuf>()
                    .to_string_lossy()
                    .into_owned()
            })
        })
        .collect()
}

fn patch_input(
    args: &[String],
    source: &str,
    node: Node<'_>,
    cwd: Option<&Path>,
    git: bool,
) -> Vec<String> {
    if args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--check" | "--stat" | "--numstat" | "--summary" | "--dry-run"
        )
    }) {
        return Vec::new();
    }
    let mut strip = usize::from(git);
    for (i, arg) in args.iter().enumerate() {
        if let Some(value) = arg.strip_prefix("-p").filter(|v| !v.is_empty()) {
            let Ok(value) = value.parse() else {
                return Vec::new();
            };
            strip = value;
        } else if arg == "-p" {
            let Some(value) = args.get(i + 1).and_then(|v| v.parse().ok()) else {
                return Vec::new();
            };
            strip = value;
        }
        if matches!(arg.as_str(), "-d" | "--directory") || arg.starts_with("--directory=") {
            return Vec::new();
        }
    }
    let mut text = heredoc(source, node);
    if text.is_none() {
        let input = if git {
            operands(args, &["-p", "--include", "--exclude"])
                .first()
                .copied()
        } else {
            args.windows(2)
                .find(|pair| matches!(pair[0].as_str(), "-i" | "--input"))
                .map(|pair| pair[1].as_str())
        };
        let redirected = patch_redirect(source, node);
        if let Some(path) = input
            .or(redirected.as_deref())
            .and_then(|p| resolve(p, cwd))
        {
            if std::fs::metadata(&path).is_ok_and(|m| m.len() <= 1024 * 1024) {
                text = std::fs::read_to_string(path).ok();
            }
        }
    }
    text.map(|text| patch_paths(&text, strip))
        .unwrap_or_default()
}

fn inline_paths(code: &str, javascript: bool, cwd: Option<&Path>) -> Vec<LiteralWriteTarget> {
    fn text<'a>(node: Node<'_>, code: &'a str) -> &'a str {
        node.utf8_text(code.as_bytes()).unwrap_or("")
    }
    fn string(node: Node<'_>, code: &str) -> Option<String> {
        let raw = text(node, code);
        (node.kind() == "string" && (raw.starts_with('\'') || raw.starts_with('"')))
            .then(|| literal(raw))
            .flatten()
    }
    fn path(node: Node<'_>, code: &str, bindings: &HashMap<String, String>) -> Option<String> {
        if node.kind() == "identifier" {
            return bindings.get(text(node, code)).cloned();
        }
        if let Some(value) = string(node, code) {
            return Some(value);
        }
        if node.kind() == "call" {
            let name = text(node.child_by_field_name("function")?, code);
            if matches!(name, "Path" | "pathlib.Path") {
                return string(node.child_by_field_name("arguments")?.named_child(0)?, code);
            }
        }
        None
    }
    fn straight_line(node: Node<'_>) -> bool {
        let mut parent = node.parent();
        while let Some(ancestor) = parent {
            if !matches!(
                ancestor.kind(),
                "module"
                    | "program"
                    | "expression_statement"
                    | "lexical_declaration"
                    | "variable_declaration"
            ) {
                return false;
            }
            parent = ancestor.parent();
        }
        true
    }
    fn visit(
        node: Node<'_>,
        code: &str,
        bindings: &mut HashMap<String, String>,
        cwd: &mut Option<PathBuf>,
        out: &mut Vec<LiteralWriteTarget>,
    ) {
        if matches!(
            node.kind(),
            "function_definition"
                | "function_declaration"
                | "arrow_function"
                | "lambda"
                | "class_definition"
        ) {
            return;
        }
        if matches!(
            node.kind(),
            "assignment" | "variable_declarator" | "assignment_expression"
        ) {
            let left = node
                .child_by_field_name("left")
                .or_else(|| node.child_by_field_name("name"));
            let right = node
                .child_by_field_name("right")
                .or_else(|| node.child_by_field_name("value"));
            if let Some(left) = left.filter(|left| left.kind() == "identifier") {
                let name = text(left, code).to_string();
                // Only straight-line, top-level assignments establish literals.
                let value = right
                    .filter(|_| straight_line(node))
                    .and_then(|right| path(right, code, bindings));
                bindings.remove(&name);
                if let Some(value) = value {
                    bindings.insert(name, value);
                }
            }
        }
        if matches!(node.kind(), "call" | "call_expression") {
            if let (Some(function), Some(arguments)) = (
                node.child_by_field_name("function"),
                node.child_by_field_name("arguments"),
            ) {
                let name = text(function, code);
                let first = arguments.named_child(0);
                if matches!(name, "os.chdir" | "process.chdir") {
                    *cwd = first
                        .filter(|_| straight_line(node))
                        .and_then(|folder| path(folder, code, bindings))
                        .and_then(|folder| resolve(&folder, cwd.as_deref()));
                }
                let target = if name == "open"
                    && arguments
                        .named_child(1)
                        .and_then(|n| string(n, code))
                        .is_some_and(|mode| mode.starts_with(['w', 'a']))
                {
                    first.and_then(|node| path(node, code, bindings))
                } else if name == "writeFileSync" || name.ends_with(".writeFileSync") {
                    first.and_then(|node| path(node, code, bindings))
                } else if name.ends_with(".write_text") {
                    function
                        .child_by_field_name("object")
                        .and_then(|object| path(object, code, bindings))
                } else {
                    None
                };
                if let Some(path) = target.and_then(|target| resolve(&target, cwd.as_deref())) {
                    out.push(LiteralWriteTarget {
                        path,
                        allows_returned_descendants: false,
                        creates: true,
                    });
                }
            }
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            visit(child, code, bindings, cwd, out);
        }
    }
    let language = if javascript {
        tree_sitter_javascript::LANGUAGE.into()
    } else {
        tree_sitter_python::LANGUAGE.into()
    };
    let Some(tree) = super::scan_limit::parse(code, &language) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    visit(
        tree.root_node(),
        code,
        &mut HashMap::new(),
        &mut cwd.map(Path::to_owned),
        &mut paths,
    );
    paths
}

enum WritePass<'a> {
    Shell { has_script: &'a mut bool },
    Script,
}

fn command_writes(
    source: &str,
    node: Node<'_>,
    cwd: Option<&Path>,
    compounds_within: &[std::ops::Range<usize>],
    pass: &mut WritePass<'_>,
) -> Vec<LiteralWriteTarget> {
    let mut wrapper = node;
    while let Some(parent) = wrapper.parent() {
        if matches!(parent.kind(), "redirected_statement" | "list" | "pipeline") {
            let mut cursor = parent.walk();
            if parent.kind() != "redirected_statement"
                && parent
                    .named_children(&mut cursor)
                    .last()
                    .is_none_or(|last| last.id() != wrapper.id())
            {
                break;
            }
            wrapper = parent;
        } else {
            break;
        }
    }
    let bindings = preceding_bindings(source, node);
    let mut paths = Vec::new();
    // Also the redirects bash applies to this command that the walk above
    // can miss: those before its name and after a `!`. A compound command's
    // redirects are read once, where it starts (see `compound_writes`),
    // except for compound commands inside `compounds_within`, which the
    // directory walk does not visit.
    if matches!(pass, WritePass::Shell { .. }) {
        redirected(source, wrapper, &bindings, &mut paths);
        for redirect in super::redirect_args::owned(node).into_iter().chain(
            super::redirect_args::compound_redirects(node)
                .into_iter()
                .filter(|redirect| {
                    compounds_within
                        .iter()
                        .any(|range| range.contains(&redirect.start_byte()))
                }),
        ) {
            redirected(source, redirect, &bindings, &mut paths);
        }
    }
    let mut cursor = node.walk();
    let mut words: Vec<_> = node
        .children(&mut cursor)
        .filter(|child| {
            (child.is_named() || child.kind() == "$" || bare_comparison_word(*child, source))
                && !child.kind().contains("redirect")
                && child.kind() != "variable_assignment"
        })
        .collect();
    // Words after a file redirect's target are arguments of the command.
    words.extend(
        super::redirect_args::owned(node)
            .into_iter()
            .flat_map(super::redirect_args::trailing),
    );
    words.sort_by_key(Node::start_byte);
    let parts = shell_words(source, words.into_iter());
    // Keep unknown operands in position so they cannot turn an input into a
    // destination; the sentinel is discarded by literal() before resolution.
    let words: Vec<_> = parts
        .iter()
        .map(|part| {
            shell_word(part, &bindings).unwrap_or_else(|| {
                if part.starts_with("--target-directory=") {
                    "--target-directory=$unknown".into()
                } else {
                    "$unknown".into()
                }
            })
        })
        .collect();
    let Some(head) = words
        .first()
        .and_then(|w| Path::new(w).file_name())
        .and_then(|w| w.to_str())
    else {
        return paths
            .iter()
            .filter_map(|p| resolve(p, cwd))
            .map(|path| LiteralWriteTarget {
                path,
                allows_returned_descendants: false,
                creates: true,
            })
            .collect();
    };
    let args = &words[1..];
    let shape = shape(head);
    if matches!(shape, Some(Shape::Interpreter)) {
        let flag = if head == "node" { "-e" } else { "-c" };
        // Interpreter source is not a shell path, so keep its quotes.
        let code = parts
            .windows(2)
            .find(|pair| pair[0] == flag)
            .map(|pair| {
                let raw = pair[1];
                if raw.len() >= 2
                    && (raw.starts_with('\'') && raw.ends_with('\'')
                        || raw.starts_with('"') && raw.ends_with('"'))
                {
                    raw[1..raw.len() - 1].to_string()
                } else {
                    String::new()
                }
            })
            .or_else(|| heredoc(source, wrapper));
        match pass {
            WritePass::Shell { has_script } => **has_script |= code.is_some(),
            WritePass::Script => {
                return code
                    .map(|code| inline_paths(&code, head == "node", cwd))
                    .unwrap_or_default();
            }
        }
    } else if matches!(pass, WritePass::Script) {
        return Vec::new();
    }
    let mut copy_or_move_directory = false;
    let targets: Vec<String> = match shape {
        Some(Shape::Tee) => operands(args, &[]).into_iter().map(str::to_owned).collect(),
        Some(Shape::Remove) => operands(
            args,
            if head == "truncate" {
                &["-s", "--size", "-r", "--reference"]
            } else {
                &[]
            },
        )
        .into_iter()
        .map(str::to_owned)
        .collect(),
        Some(Shape::Touch) => operands(args, &["-t", "-d", "-r", "--date", "--reference"])
            .into_iter()
            .filter(|p| resolve(p, cwd).is_some_and(|p| !p.exists()))
            .map(str::to_owned)
            .collect(),
        Some(Shape::Destination) => {
            let target_dir = args
                .windows(2)
                .find(|pair| matches!(pair[0].as_str(), "-t" | "--target-directory"))
                .map(|pair| pair[1].as_str())
                .or_else(|| {
                    args.iter()
                        .find_map(|a| a.strip_prefix("--target-directory="))
                });
            let operands = operands(args, &["-m", "-o", "-g", "-t", "--target-directory"]);
            let destination =
                target_dir.or_else(|| (operands.len() >= 2).then(|| *operands.last().unwrap()));
            if let Some(destination) = destination {
                if resolve(destination, cwd).is_some_and(|p| p.is_dir()) {
                    let source_count = if target_dir.is_some() {
                        operands.len()
                    } else {
                        operands.len() - 1
                    };
                    operands[..source_count]
                        .iter()
                        .filter_map(|source| {
                            let source = literal(source)?;
                            let name = Path::new(&source).file_name()?;
                            Some(
                                Path::new(destination)
                                    .join(name)
                                    .to_string_lossy()
                                    .into_owned(),
                            )
                        })
                        .collect()
                } else {
                    // A directory created by the job might not exist here yet.
                    // A lone destination without directory syntax could be a file.
                    copy_or_move_directory = matches!(head, "cp" | "mv")
                        && (destination.ends_with('/')
                            || target_dir.is_some()
                            || operands.len() > 2);
                    vec![destination.to_owned()]
                }
            } else {
                Vec::new()
            }
        }
        Some(Shape::InPlace)
            if args.iter().any(|a| {
                a == "--in-place"
                    || a.starts_with("--in-place=")
                    || a.starts_with("-i")
                    || (a.starts_with('-') && !a.starts_with("--") && a.contains('i'))
            }) =>
        {
            let mut files = operands(args, &["-e", "-pe", "-ne", "--expression", "-f", "--file"]);
            if head == "sed" && files.first() == Some(&"") {
                files.remove(0);
            }
            if head == "sed"
                && !args
                    .iter()
                    .any(|a| a == "-e" || a.starts_with("-e") || a == "-f")
                && !files.is_empty()
            {
                files.remove(0);
            }
            // BSD sed's separate empty backup suffix is not a file operand.
            files
                .into_iter()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        }
        Some(Shape::Patch) => patch_input(args, source, wrapper, cwd, false),
        Some(Shape::Git) => match args.first().map(String::as_str) {
            Some("apply") => patch_input(&args[1..], source, wrapper, cwd, true),
            Some("checkout") => args
                .iter()
                .position(|a| a == "--")
                .map(|i| args[i + 1..].to_vec())
                .unwrap_or_default(),
            Some("restore") => operands(&args[1..], &["-s", "--source"])
                .into_iter()
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        },
        Some(Shape::Formatter) => {
            let check = args.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "--check" | "--check-only" | "--help" | "-h" | "--version" | "--diff"
                )
            }) || args.iter().any(|a| a == "--emit=stdout")
                || args
                    .windows(2)
                    .any(|pair| pair[0] == "--emit" && pair[1] == "stdout")
                || head == "black" && args.iter().any(|a| matches!(a.as_str(), "--code" | "-c"));
            let unknown = node
                .utf8_text(source.as_bytes())
                .is_ok_and(|text| text.contains(['$', '`']));
            let writes = !check
                && !(head == "cargo" && unknown)
                && match head {
                    "cargo" => args.first().is_some_and(|a| a == "fmt"),
                    "rustfmt" | "black" => true,
                    "prettier" => args.iter().any(|a| a == "--write"),
                    "biome" => {
                        args.first()
                            .is_some_and(|a| matches!(a.as_str(), "format" | "check"))
                            && args.iter().any(|a| a == "--write")
                    }
                    "gofmt" => args.iter().any(|a| a == "-w"),
                    "ruff" => args.first().is_some_and(|a| a == "format"),
                    _ => false,
                };
            if !writes {
                Vec::new()
            } else if head == "cargo" {
                // It writes the package's sources, never the manifest itself.
                let manifest = args
                    .windows(2)
                    .find(|pair| pair[0] == "--manifest-path")
                    .map(|pair| pair[1].as_str())
                    .or_else(|| {
                        args.iter()
                            .find_map(|arg| arg.strip_prefix("--manifest-path="))
                    });
                let folder = manifest
                    .and_then(|path| Path::new(path).parent()?.to_str())
                    .filter(|folder| !folder.is_empty());
                vec![folder.unwrap_or(".").into()]
            } else {
                let start = usize::from(matches!(head, "biome" | "ruff"));
                let files = operands(
                    &args[start..],
                    &[
                        "--config",
                        "--config-path",
                        "--line-length",
                        "--target-version",
                        "--edition",
                    ],
                );
                if files.is_empty() && matches!(head, "biome" | "ruff") {
                    vec![".".into()]
                } else {
                    files.into_iter().map(str::to_owned).collect()
                }
            }
        }
        _ => Vec::new(),
    };
    let descendant_eligible = copy_or_move_directory || matches!(shape, Some(Shape::Formatter));
    let creates = match shape {
        Some(Shape::Tee | Shape::Touch) => true,
        // A copy of a folder can hold any number of files.
        Some(Shape::Destination) => {
            head == "cp" && !copy_or_move_directory && !args.iter().any(|arg| copies_folders(arg))
        }
        _ => false,
    };
    paths
        .iter()
        .map(|path| (path, false, true))
        .chain(
            targets
                .iter()
                .map(|path| (path, descendant_eligible, creates)),
        )
        .filter_map(|(path, descendant_eligible, creates)| {
            let word = literal(path)?;
            // This names a folder.
            let creates = creates && !word.ends_with(['/', '\\']);
            let path = resolve(&word, cwd)?;
            Some(LiteralWriteTarget {
                creates,
                allows_returned_descendants: descendant_eligible
                    && (copy_or_move_directory || path.is_dir()),
                path,
            })
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn literal_write_targets(
    command: &str,
    cwd: &Path,
    known_directory: &dyn Fn(&Path) -> bool,
) -> Vec<LiteralWriteTarget> {
    runon_targets(command, cwd, cwd, known_directory)
}

/// The literal write targets of a command that starts in `cwd` within the
/// checkout `root`. For shell writes, keep checking existing files in likely
/// folders after an unresolved `cd`. For interpreter bodies, a guessed base
/// is not enough to refuse a relative write.
pub(crate) fn runon_targets(
    command: &str,
    cwd: &Path,
    root: &Path,
    known_directory: &dyn Fn(&Path) -> bool,
) -> Vec<LiteralWriteTarget> {
    let mut paths: Vec<LiteralWriteTarget> = Vec::new();
    let mut add = |targets: Vec<LiteralWriteTarget>| {
        for target in targets {
            if let Some(existing) = paths.iter_mut().find(|entry| entry.path == target.path) {
                // Every write to a path must qualify for the directory exemption.
                existing.allows_returned_descendants &= target.allows_returned_descendants;
                existing.creates &= target.creates;
            } else {
                paths.push(target);
            }
        }
    };
    let mut scan = |mut pass: WritePass<'_>| {
        let scripts = matches!(pass, WritePass::Script);
        walk_write_commands(
            command,
            cwd,
            root,
            known_directory,
            scripts,
            &mut |node, cwd, guesses| {
                let mut writes = |cwd: Option<&Path>| {
                    // A compound command's redirects open once, before it runs, in the
                    // directory it starts in.
                    let mut targets = if scripts {
                        Vec::new()
                    } else {
                        compound_writes(command, node, cwd)
                    };
                    if !matches!(node.kind(), "command" | "redirected_statement") {
                        return targets;
                    }
                    targets.extend(command_writes(command, node, cwd, &[], &mut pass));
                    // The grammar nests what follows a heredoc opener on its line, as in
                    // `cat <<E | tee out`, under the opener, where the walk doesn't go.
                    // Those commands all run in this command's directory, and so do the
                    // compound commands among them.
                    let heredocs: Vec<_> = super::redirect_args::owned(node)
                        .into_iter()
                        .filter(|redirect| redirect.kind() == "heredoc_redirect")
                        .map(|redirect| redirect.byte_range())
                        .collect();
                    for nested in heredoc_line_commands(command, node) {
                        targets.extend(command_writes(command, nested, cwd, &heredocs, &mut pass));
                    }
                    targets
                };
                let known = writes(cwd);
                let mut guessed = Vec::new();
                if !scripts {
                    for guess in guesses {
                        guessed.extend(writes(Some(guess)).into_iter().filter(|target| {
                            !known.iter().any(|known| known.path == target.path)
                                && std::fs::symlink_metadata(&target.path).is_ok()
                        }));
                    }
                }
                add(known);
                add(guessed);
            },
        );
    };
    let mut has_script = false;
    scan(WritePass::Shell {
        has_script: &mut has_script,
    });
    if has_script {
        // Keep the shell fallback for cd - while letting scripts place writes
        // in the actual previous directory when it can be recovered.
        scan(WritePass::Script);
    }
    if let Some(tree) = super::scan::parse_tree_best_effort(command) {
        // A function's redirects open in the directory it is called from,
        // which is the starting one only if nothing changes directory.
        let root = tree.root_node();
        let call_cwd = (!changes_directory(command, root)).then_some(cwd);
        let mut targets = Vec::new();
        for redirect in super::redirect_args::function_redirects(root) {
            redirected(command, redirect, &HashMap::new(), &mut targets);
        }
        add(targets
            .iter()
            .filter_map(|path| resolve(path, call_cwd))
            .map(|path| LiteralWriteTarget {
                path,
                allows_returned_descendants: false,
                creates: true,
            })
            .collect());
    }
    paths
}

/// Files the redirects of compound commands written around `node` write,
/// such as `out` in `( cd sub && x ) > out`. Bash opens them just before
/// `node` runs, in `cwd`.
fn compound_writes(source: &str, node: Node<'_>, cwd: Option<&Path>) -> Vec<LiteralWriteTarget> {
    let bindings = preceding_bindings(source, node);
    let mut paths = Vec::new();
    for statement in super::redirect_args::compound_statements_of(node) {
        let mut cursor = statement.walk();
        for redirect in statement.children_by_field_name("redirect", &mut cursor) {
            redirected(source, redirect, &bindings, &mut paths);
        }
    }
    paths
        .iter()
        .filter_map(|path| resolve(path, cwd))
        .map(|path| LiteralWriteTarget {
            path,
            allows_returned_descendants: false,
            creates: true,
        })
        .collect()
}

/// Whether an argument of `cp` lets it copy folders.
fn copies_folders(arg: &str) -> bool {
    match arg.strip_prefix("--") {
        Some(long) => matches!(long, "recursive" | "archive" | "parents"),
        None => arg.starts_with('-') && arg.contains(['r', 'R', 'a', 'd']),
    }
}

/// Commands written after a heredoc opener on its line, which bash runs in
/// the same directory as the command with the heredoc. Empty when one of
/// them may change directory first, since their directory is then unknown.
fn heredoc_line_commands<'tree>(source: &str, command: Node<'tree>) -> Vec<Node<'tree>> {
    let mut nested = Vec::new();
    for redirect in super::redirect_args::owned(command) {
        if redirect.kind() == "heredoc_redirect" {
            let mut cursor = redirect.walk();
            for child in redirect.named_children(&mut cursor) {
                collect_commands(child, &mut nested);
            }
        }
    }
    if nested.iter().any(|node| changes_directory(source, *node)) {
        return Vec::new();
    }
    nested
}

fn collect_commands<'tree>(node: Node<'tree>, out: &mut Vec<Node<'tree>>) {
    if node.kind() == "heredoc_body" {
        return;
    }
    if node.kind() == "command" {
        out.push(node);
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        collect_commands(child, out);
    }
}

/// Whether any command in `node` starts with a builtin that can change
/// directory, or with a word that is not a literal.
fn changes_directory(source: &str, node: Node<'_>) -> bool {
    let mut commands = Vec::new();
    collect_commands(node, &mut commands);
    commands.iter().any(|command| {
        command
            .child_by_field_name("name")
            .and_then(|name| literal(name.utf8_text(source.as_bytes()).ok()?))
            .is_none_or(|name| {
                matches!(
                    name.as_str(),
                    "cd" | "pushd" | "popd" | "source" | "." | "eval" | "builtin" | "command"
                )
            })
    })
}

#[cfg(test)]
mod tests {
    use aft_base::test_links::RealPath as _;
    use std::path::Path;

    use super::literal_write_targets;

    #[test]
    fn bare_comparison_arguments_are_write_targets() {
        let project = tempfile::tempdir().unwrap();
        // macOS temp folders sit behind the /var -> /private/var link, and
        // the scanner reports resolved paths.
        let root = &project.path().real_path().unwrap();
        for (command, operator) in [("rm a == b", "=="), ("(rm a =~ b )", "=~")] {
            let targets = literal_write_targets(command, root, &Path::is_dir);
            let paths: Vec<_> = targets.into_iter().map(|target| target.path).collect();
            assert_eq!(
                paths,
                [root.join("a"), root.join(operator), root.join("b")],
                "{command}"
            );
        }
    }
}
