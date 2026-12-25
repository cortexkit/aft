//! Generated multi-line scripts: a script for which the grammar runs a
//! statement across the end of a line is unreadable, or read as the same
//! script with `;` at the ends of its statements.
//!
//! Each script is built from lines whose ends are known. Every line end that
//! bash reads as the end of a statement (not a line continuation, not a line
//! ending in `|`, `&&` or `||`, not a heredoc opener or body line) is
//! recorded. A parse joins lines when a node that bash ends at a newline (a
//! simple command, declaration, `unset`, test, assignment, redirect,
//! pipeline or list) spans a recorded line end outside any nested command
//! list, quoted text or heredoc. That check reads the grammar's tree
//! directly, independently of how readability finds the newline.

use tree_sitter::{Node, Parser};

use super::redirect_args_tests::{scan, unreadable};

pub(super) struct Rng(pub(super) u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64: deterministic, so a failure names a reproducible script.
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub(super) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub(super) fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }

    pub(super) fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

#[derive(Default)]
struct Script {
    text: String,
    /// Offsets of the newlines that end a statement in bash.
    ends: Vec<usize>,
}

impl Script {
    fn push(&mut self, text: &str) {
        self.text.push_str(text);
    }

    fn end_statement(&mut self) {
        self.ends.push(self.text.len());
        self.text.push('\n');
    }
}

// No single quotes, so a script can be wrapped in `bash -c '…'`.
const STAGES: &[&str] = &[
    "a",
    "b x",
    "cat",
    "grep -n x",
    "head -20",
    "unset",
    "unset v",
    "unset -f",
    "export -n",
    "export -n v",
    "export",
    "declare",
    "readonly",
    "local",
    "v=1",
    "v=1 c",
    "[ -n x ]",
    "test -n x",
    "[[ -n x ]]",
    "(( 1 ))",
    "! a",
    "{ a; }",
    "( a )",
    "rm important",
    "git push origin main",
    "reboot",
    "time a",
    "echo $(a)",
    "x=$(a)",
    "a <<<x",
    "echo \"q r\"",
    "c \\\\",
];

const REDIRECTS: &[&str] = &[
    "",
    "",
    "",
    " 2>&1",
    " >out",
    " </dev/null",
    " >>log",
    " 2>/dev/null",
];

const PIPES: &[&str] = &[" | ", " |& ", "|", " | "];

const JOINERS: &[&str] = &[" && ", " || ", " ; ", " & "];

const JOIN_PRONE_LAST: &[&str] = &["unset", "export -n", "c", "unset v", "local", "declare"];

fn stage(rng: &mut Rng, script: &mut Script) {
    let stage = rng.pick(STAGES);
    script.push(stage);
    script.push(rng.pick(REDIRECTS));
}

fn pipeline(rng: &mut Rng, script: &mut Script) {
    for index in 0..=rng.below(4) {
        if index > 0 {
            script.push(rng.pick(PIPES));
        }
        stage(rng, script);
    }
}

fn statement(rng: &mut Rng, script: &mut Script) {
    pipeline(rng, script);
    if rng.chance(25) {
        script.push(rng.pick(JOINERS));
        pipeline(rng, script);
    }
}

/// Ends a line: a statement end, a comment, or a newline bash reads as
/// part of the statement (continuation, `|`, `&&`), followed by more words.
fn line_end(rng: &mut Rng, script: &mut Script) {
    match rng.below(10) {
        0 => {
            script.push(" # c");
            script.end_statement();
        }
        1 => {
            // A comment keeps its trailing backslash: the newline is real.
            script.push(" # c \\");
            script.end_statement();
        }
        2 => {
            // An escaped backslash leaves a real newline.
            script.push(" \\\\");
            script.end_statement();
        }
        3 => {
            script.push(" \\\n");
            script.push(rng.pick(&["y", "y z", "push --force"]));
            script.end_statement();
        }
        4 => {
            script.push(rng.pick(&[" |\n", " &&\n", " ||\n", " |&\n"]));
            statement(rng, script);
            script.end_statement();
        }
        _ => script.end_statement(),
    }
}

fn heredoc(rng: &mut Rng, script: &mut Script) {
    let dash = rng.chance(30);
    script.push(if dash { "cat <<-E" } else { "cat <<E" });
    script.push(rng.pick(&[
        "",
        " | grep x",
        " > out",
        " 2>&1 | tee out",
        " && b",
        " | a | b",
    ]));
    script.push("\n");
    for _ in 0..=rng.below(2) {
        script.push(if dash { "\tbody line\n" } else { "body line\n" });
    }
    script.push(if dash { "\tE" } else { "E" });
    script.end_statement();
}

/// A pipeline of three or more stages whose first stage has a redirect,
/// some lines, then a redirected pipeline: the shape the grammar joins.
fn join_prone(rng: &mut Rng, script: &mut Script) {
    stage(rng, script);
    script.push(" 2>&1 | ");
    stage(rng, script);
    for _ in 0..rng.below(2) {
        script.push(" | ");
        stage(rng, script);
    }
    script.push(" | ");
    script.push(rng.pick(JOIN_PRONE_LAST));
    script.end_statement();
    for _ in 0..=rng.below(3) {
        script.push(rng.pick(&[
            "rm important",
            "git push origin main",
            "reboot",
            "d",
            "rm -rf y",
        ]));
        script.end_statement();
    }
    stage(rng, script);
    script.push(rng.pick(&[" 2>&1 | e", " 2>&1", " </dev/null", " 2>&1 && e"]));
    script.end_statement();
}

fn block(rng: &mut Rng, script: &mut Script, depth: usize) {
    let (open, close) = [
        ("{", "}"),
        ("(", ")"),
        ("if a; then", "fi"),
        ("while a; do", "done"),
        ("for i in a b; do", "done"),
        ("case x in\na)", ";;\nesac"),
        ("f() {", "}"),
        ("x=$(", ")"),
    ][rng.below(8)];
    script.push(open);
    script.end_statement();
    lines(rng, script, depth + 1);
    script.push(close);
    script.push(rng.pick(REDIRECTS));
    script.end_statement();
}

fn lines(rng: &mut Rng, script: &mut Script, depth: usize) {
    for _ in 0..=rng.below(3) {
        match rng.below(10) {
            0 | 1 if depth < 2 => block(rng, script, depth),
            2 => heredoc(rng, script),
            3 | 4 => join_prone(rng, script),
            _ => {
                statement(rng, script);
                line_end(rng, script);
            }
        }
    }
}

const ENDS_AT_NEWLINE: &[&str] = &[
    "command",
    "declaration_command",
    "unset_command",
    "test_command",
    "variable_assignment",
    "variable_assignments",
    "file_redirect",
    "herestring_redirect",
    "pipeline",
    "list",
    "negated_command",
    "redirected_statement",
];

/// Nodes whose own newlines are command separators, quoted text or heredoc
/// lines.
const OPAQUE: &[&str] = &[
    "command_substitution",
    "process_substitution",
    "subshell",
    "compound_statement",
    "do_group",
    "if_statement",
    "case_statement",
    "while_statement",
    "for_statement",
    "function_definition",
    "heredoc_redirect",
    "string",
    "raw_string",
    "array",
];

fn inside_opaque(node: Node<'_>, at: usize) -> bool {
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    children.into_iter().any(|child| {
        child.start_byte() <= at
            && at < child.end_byte()
            && (OPAQUE.contains(&child.kind()) || inside_opaque(child, at))
    })
}

fn joined(node: Node<'_>, ends: &[usize]) -> bool {
    if ENDS_AT_NEWLINE.contains(&node.kind())
        && ends.iter().any(|&end| {
            node.start_byte() < end && end < node.end_byte() && !inside_opaque(node, end)
        })
    {
        return true;
    }
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    children.into_iter().any(|child| joined(child, ends))
}

fn grammar_joins(script: &str, ends: &[usize]) -> bool {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .unwrap();
    let tree = parser.parse(script, None).unwrap();
    joined(tree.root_node(), ends)
}

/// The commands that `line` runs, or `None` when it is unreadable.
fn commands(line: &str) -> Option<Vec<String>> {
    let asks = scan(line);
    (!unreadable(&asks)).then(|| {
        asks.iter()
            .filter(|ask| ask.kind == super::PermissionKind::Bash)
            .flat_map(|ask| ask.patterns.iter())
            .map(|pattern| pattern.replace('\n', ";"))
            .collect()
    })
}

/// `line` with `;` in place of the newlines at `ends`, except where a comment
/// would swallow it, after a word that opens a block, where bash refuses it, and
/// behind a heredoc's last line, which has to stand alone.
fn separated(line: &str, ends: &[usize]) -> String {
    let mut text = line.as_bytes().to_vec();
    for &end in ends {
        let start = line[..end].rfind('\n').map_or(0, |at| at + 1);
        let before = &line[start..end];
        let opens = before == "a)"
            || ["{", "(", "; do", "; then"]
                .iter()
                .any(|opener| before.ends_with(opener));
        let ends_heredoc = before.trim_start_matches('\t') == "E";
        if !before.contains('#') && !opens && !ends_heredoc {
            text[end] = b';';
        }
    }
    String::from_utf8(text).unwrap()
}

#[test]
fn a_line_joined_parse_is_unreadable_or_read_as_separate_commands() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut failures = Vec::new();
    let (mut total, mut joins, mut repaired, mut readable) = (0, 0, 0, 0);
    for round in 0..6000 {
        let mut script = Script::default();
        lines(&mut rng, &mut script, 0);
        let inner = script.text.trim_end_matches('\n').to_owned();
        script.ends.retain(|&end| end < inner.len());
        // Run the script as written, through `bash -c`, inside `$( )`, and
        // as the body of a redirected group.
        let (line, offset, oracle) = match round % 4 {
            0 => (inner.clone(), 0, true),
            1 => (format!("bash -c '{inner}'"), "bash -c '".len(), false),
            2 => (format!("y=$({inner})"), "y=$(".len(), true),
            _ => (format!("{{ {inner}\n}} > out"), "{ ".len(), true),
        };
        let ends: Vec<_> = script.ends.iter().map(|end| end + offset).collect();
        let is_joined = if oracle {
            grammar_joins(&line, &ends)
        } else {
            grammar_joins(&inner, &script.ends)
        };
        total += 1;
        let asks = scan(&line);
        let is_unreadable = unreadable(&asks);
        if is_joined {
            joins += 1;
            if !is_unreadable {
                repaired += 1;
                let apart = separated(&line, &ends);
                let (read, expected) = (commands(&line), commands(&apart));
                if read != expected {
                    failures.push((line.clone(), read, expected));
                }
            }
        }
        if !is_unreadable {
            readable += 1;
        }
    }
    println!("scripts={total} joined_by_grammar={joins} repaired={repaired} readable={readable}");
    assert!(
        failures.is_empty(),
        "{} joined parses misread: {failures:#?}",
        failures.len()
    );
    // The generator must reach the shapes the grammar joins, and still
    // produce readable scripts.
    assert!(joins >= 50, "only {joins} joined parses generated");
    assert!(repaired >= 10, "only {repaired} joined parses repaired");
    assert!(readable >= 200, "only {readable} readable scripts");
}

/// The oracle itself: it finds the known joins and none in their
/// separated spellings.
#[test]
fn the_join_oracle_finds_known_joins() {
    for (script, end_at) in [
        (
            "a 2>&1 | b | unset\nrm important\ngit push 2>&1",
            vec![18, 31],
        ),
        ("a 2>&1 | b | c\nd\nrm -rf y 2>&1 | e", vec![14, 16]),
    ] {
        assert!(grammar_joins(script, &end_at), "{script:?}");
        let separated = script.replace('\n', ";");
        assert!(!grammar_joins(&separated, &[]), "{separated:?}");
    }
    assert!(!grammar_joins("a 2>&1 | b\nrm -rf y 2>&1 | e", &[10]));
}
