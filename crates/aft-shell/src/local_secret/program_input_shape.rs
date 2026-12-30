//! Recognize a password intended for stdin without changing the saved web key route.

use super::sudo_shape::{bash_tree, is_wrapper, literal, text};
use secret_rules::placeholder::{parse_at, parse_exact, PLACEHOLDER_PREFIX};
use tree_sitter::Node;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProgramInput {
    pub label: String,
    pub program: String,
    pub args: Vec<String>,
    /// End of the literal argv in the original command, for permission scanning.
    pub words_end: usize,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Shape {
    Other,
    NearMiss(String),
    Program(ProgramInput),
    Windows,
}

pub fn classify(source: &str, windows: bool) -> Shape {
    if !source.contains(PLACEHOLDER_PREFIX) {
        return Shape::Other;
    }
    if windows
        && source.split_once('|').is_some_and(|(left, right)| {
            only_placeholder(left.trim()).is_some()
                && right
                    .trim_start()
                    .strip_prefix('&')
                    .is_some_and(|part| !part.trim().is_empty())
        })
    {
        return Shape::Windows;
    }
    let Some(tree) = bash_tree(source) else {
        return Shape::Other;
    };
    let root = tree.root_node();
    if let Some(program) = simple(root, source) {
        return if windows {
            Shape::Windows
        } else {
            Shape::Program(program)
        };
    }
    input_mention(root, source).map_or(Shape::Other, |label| Shape::NearMiss(label.to_owned()))
}

fn simple(root: Node<'_>, source: &str) -> Option<ProgramInput> {
    let [top] = named(root).collect::<Vec<_>>().try_into().ok()?;
    if root.has_error() || source.trim() != text(top, source) {
        return None;
    }
    let mut parts = Vec::new();
    command_parts(top, &mut parts)?;
    let mut words = Vec::new();
    let mut label = None;
    let mut merged = false;
    let mut words_end = 0;
    for node in parts {
        match node.kind() {
            "herestring_redirect" if label.is_none() && !words.is_empty() => {
                label = Some(only_placeholder(here_word(node, source, false)?)?);
            }
            "file_redirect" if label.is_some() && !merged && text(node, source) == "2>&1" => {
                merged = true;
            }
            "command_name" | "word" | "raw_string" | "string" | "concatenation" | "number"
                if label.is_none() =>
            {
                let word = literal(text(node, source))?;
                if word.contains(PLACEHOLDER_PREFIX) {
                    return None;
                }
                words.push(word);
                words_end = node.end_byte();
            }
            _ => return None,
        }
    }
    let mut words = words.into_iter();
    let program = words
        .next()
        .filter(|name| !name.is_empty() && !wrapper(name))?;
    Some(ProgramInput {
        label: label?.to_owned(),
        program,
        args: words.collect(),
        words_end,
    })
}

fn wrapper(program: &str) -> bool {
    is_wrapper(program)
        || matches!(
            program.rsplit('/').next().unwrap_or(program),
            "command"
                | "builtin"
                | "exec"
                | "time"
                | "env"
                | "nohup"
                | "nice"
                | "setsid"
                | "stdbuf"
        )
}

fn command_parts<'tree>(node: Node<'tree>, parts: &mut Vec<Node<'tree>>) -> Option<()> {
    match node.kind() {
        "redirected_statement" => {
            let mut children = named(node);
            command_parts(children.next()?, parts)?;
            for child in children {
                if !matches!(child.kind(), "herestring_redirect" | "file_redirect") {
                    return None;
                }
                parts.push(child);
            }
        }
        "command" => parts.extend(named(node)),
        _ => return None,
    }
    Some(())
}

fn named(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.named_child_count()).filter_map(move |i| node.named_child(i as _))
}

fn here_word<'a>(node: Node<'_>, source: &'a str, allow_fd: bool) -> Option<&'a str> {
    let mut children = named(node);
    let mut word = children.next()?;
    if word.kind() == "file_descriptor" && allow_fd {
        word = children.next()?;
    }
    (word.kind() != "file_descriptor" && children.next().is_none()).then(|| text(word, source))
}

fn unquote(raw: &str) -> &str {
    for quote in ['\'', '"'] {
        if let Some(value) = raw.strip_prefix(quote).and_then(|s| s.strip_suffix(quote)) {
            return value;
        }
    }
    raw
}

fn only_placeholder(raw: &str) -> Option<&str> {
    parse_exact(unquote(raw)).map(|placeholder| placeholder.label)
}

// Two placeholders without any other text are still an attempt to supply a password.
fn placeholder_payload(raw: &str) -> Option<&str> {
    let mut rest = unquote(raw).trim();
    let first = parse_at(rest.as_bytes(), 0)?;
    while !rest.is_empty() {
        if let Some(token) = parse_at(rest.as_bytes(), 0) {
            rest = rest[token.end()..].trim_start();
        } else {
            return None;
        }
    }
    Some(first.label)
}

fn input_mention<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    let mut pending = vec![node];
    while let Some(node) = pending.pop() {
        let label = match node.kind() {
            "herestring_redirect" => here_word(node, source, true).and_then(placeholder_payload),
            "heredoc_body" => placeholder_payload(text(node, source)),
            "pipeline" => producer_label(node, source),
            "raw_string" | "string" | "word" | "concatenation"
                if source[..node.start_byte()]
                    .trim_end()
                    .strip_suffix("<<<")
                    .is_some_and(|before| !before.ends_with(['\\', '<'])) =>
            {
                // Bash's grammar can split a redirect with an explicit fd
                // into a redirect error and the actual operand node.
                placeholder_payload(text(node, source))
            }
            _ => None,
        };
        if label.is_some() {
            return label;
        }
        if matches!(node.kind(), "raw_string" | "heredoc_body") {
            continue;
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.named_children(&mut cursor).collect();
        pending.extend(children.into_iter().rev());
    }
    None
}

fn producer_label<'a>(pipeline: Node<'_>, source: &'a str) -> Option<&'a str> {
    let mut start = named(pipeline).next()?;
    while start.kind() == "redirected_statement" {
        start = start.child_by_field_name("body")?;
    }
    let mut words = named(start);
    let name = literal(text(words.next()?, source))?;
    let name = name.rsplit(['/', '\\']).next()?;
    if !matches!(name, "echo" | "printf") {
        return None;
    }
    let mut args = words.map(|arg| text(arg, source));
    let mut raw = args.next()?;
    while (name == "echo" && matches!(raw, "-n" | "-e" | "-E" | "--"))
        || (name == "printf" && (raw == "--" || matches!(unquote(raw), "%s" | "%s\\n")))
    {
        raw = args.next()?;
    }
    args.next()
        .is_none()
        .then(|| placeholder_payload(raw))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_input_shape_uses_literal_words_only() {
        for word in [
            "{{ck-secret:backup}}",
            "'{{ck-secret:backup}}'",
            "\"{{ck-secret:backup}}\"",
        ] {
            for suffix in ["", " 2>&1"] {
                let command = format!(
                    " /opt/bin/restic -r '/Volumes/My Backup' snapshots <<< {word}{suffix} "
                );
                assert_eq!(
                    classify(&command, false),
                    Shape::Program(ProgramInput {
                        label: "backup".into(),
                        program: "/opt/bin/restic".into(),
                        args: ["-r", "/Volumes/My Backup", "snapshots"]
                            .map(str::to_owned)
                            .to_vec(),
                        words_end: command.find(" snapshots").unwrap() + " snapshots".len(),
                    }),
                    "{command}"
                );
                assert_eq!(classify(&command, true), Shape::Windows, "{command}");
            }
        }
        assert!(matches!(
            classify("sudo restic <<< '{{ck-secret:x}}'", false),
            Shape::Program(_)
        ));
        assert_eq!(
            classify(r"'{{ck-secret:x}}' | & 'C:\Tools\tool.exe' arg", true),
            Shape::Windows
        );
    }

    #[test]
    fn program_input_shape_refuses_near_misses_but_leaves_web_calls_alone() {
        for command in [
            "cmd <<'EOF'\n{{ck-secret:x}}\nEOF",
            "cmd <<< '{{ck-secret:x}}'; other",
            "cmd <<< '{{ck-secret:x}}' | other",
            "cmd <<< '{{ck-secret:x}}' > out",
            "cmd 2<<< '{{ck-secret:x}}'",
            "cmd <<< '{{ck-secret:x}}' <<< '{{ck-secret:y}}'",
            "cmd <<< '{{ck-secret:x}}{{ck-secret:y}}'",
            "cmd '{{ck-secret:y}}' <<< '{{ck-secret:x}}'",
            "cmd $x <<< '{{ck-secret:x}}'",
            "A=b cmd <<< '{{ck-secret:x}}'",
            "timeout 2 cmd <<< '{{ck-secret:x}}'",
            "echo '{{ck-secret:x}}' | cmd",
            "printf '%s\\n' '{{ck-secret:x}}' | cmd",
            "cmd <<< '{{ck-secret:x}}' # another word",
        ] {
            assert_eq!(
                classify(command, false),
                Shape::NearMiss("x".into()),
                "{command}"
            );
        }
        for command in [
            "curl -H 'Authorization: Bearer {{ck-secret:x}}'",
            "curl -H @- <<< 'Authorization: Bearer {{ck-secret:x}}'",
            "echo \"literal <<< '{{ck-secret:x}}'\"",
            "echo 'Authorization: Bearer {{ck-secret:x}}' | curl -H @-",
        ] {
            assert_eq!(classify(command, false), Shape::Other, "{command}");
        }
    }
}
