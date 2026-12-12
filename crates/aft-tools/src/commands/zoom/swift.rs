use tree_sitter::{Node, Point};

use crate::parser::node_text;
use crate::symbols::Symbol;

pub(super) struct Arguments<'a> {
    labels: Vec<&'a str>,
    closed: bool,
    canonical: bool,
}

pub(super) fn signature_prefix(arguments: &str) -> Option<&str> {
    if let Some(closed) = arguments.strip_suffix(')') {
        // A closed selector specifies external labels, not declaration text.
        if closed.trim().is_empty()
            || closed.trim_end().strip_suffix(':').is_some_and(|labels| {
                labels
                    .split(':')
                    .all(|label| selector_label(label).is_some())
            })
        {
            return None;
        }
    }
    (!arguments.trim().is_empty()).then(|| arguments.trim_start())
}

pub(super) fn parse_selector<'a>(name: &str, arguments: &'a str) -> Option<Arguments<'a>> {
    let arguments = arguments.trim_end();
    let closed = arguments.strip_suffix(')');
    let compact = closed.unwrap_or(arguments).trim_end();
    if closed.is_some() && compact.is_empty() {
        return Some(Arguments {
            labels: Vec::new(),
            closed: true,
            canonical: true,
        });
    }
    // Handle both canonical selectors and hybrids such as `(_ request:forRetry:)`.
    if let Some(compact) = compact.strip_suffix(':') {
        let fields = || compact.split(':');
        if let Some(labels) = fields().map(|text| external_label(text, false)).collect() {
            return Some(Arguments {
                labels,
                closed: closed.is_some(),
                canonical: fields().all(|text| selector_label(text).is_some()),
            });
        }
    }
    let subscript = name.rsplit(['.', ':']).next() == Some("subscript");
    let (labels, closed) = declaration_labels(arguments, subscript)?;
    Some(Arguments {
        labels,
        closed,
        canonical: false,
    })
}

fn selector_label(text: &str) -> Option<&str> {
    let label = text.trim().trim_matches('`');
    (!label.is_empty() && label.chars().all(|ch| ch == '_' || ch.is_alphanumeric()))
        .then_some(label)
}

fn external_label(text: &str, unlabeled_default: bool) -> Option<&str> {
    let mut words = text.split_whitespace();
    let first = selector_label(words.next()?)?;
    if let Some(local) = words.next() {
        selector_label(local)?;
        return words.next().is_none().then_some(first);
    }
    Some(if unlabeled_default { "_" } else { first })
}

// In a default expression, a balanced type-shaped clause followed by a token
// such as `(` or `.` can specialize a name. An operator like `<` in `a<b`
// must not start a group that could swallow the next parameter.
fn default_generic_end(arguments: &str, open: usize) -> Option<usize> {
    if !arguments[..open]
        .trim_end()
        .ends_with(|ch: char| ch == '_' || ch == '`' || ch.is_alphanumeric())
    {
        return None;
    }
    let start = open + 1;
    if arguments[start..].trim_start().starts_with(['<', '>']) {
        return None;
    }
    let mut groups = vec!['>'];
    let mut previous = '<';
    for (offset, ch) in arguments[start..].char_indices() {
        let arrow = previous == '-';
        previous = ch;
        match ch {
            '<' => groups.push('>'),
            '(' => groups.push(')'),
            '[' => groups.push(']'),
            '-' if arguments[start + offset + 1..].starts_with('>') => {}
            '>' if arrow => {}
            ')' | ']' | '>' => {
                if groups.pop() != Some(ch) {
                    return None;
                }
                if groups.is_empty() {
                    let end = start + offset + 1;
                    let rest = arguments[end..].trim_start();
                    return (rest.is_empty()
                        || rest.starts_with([
                            '(', '[', '.', ')', ']', '{', '}', ',', ':', ';', '?', '!', '&',
                        ]))
                    .then_some(end);
                }
            }
            // A colon in a tuple or dictionary type is valid. In an angle
            // clause it can instead come from the next parameter's label.
            ':' if groups.last() == Some(&'>') => return None,
            '_' | '`' | '.' | '?' | '!' | '@' | '&' | ':' | ',' => {}
            ch if ch.is_alphanumeric() || ch.is_whitespace() => {}
            _ => return None,
        }
    }
    None
}

fn declaration_labels(arguments: &str, subscript: bool) -> Option<(Vec<&str>, bool)> {
    let mut labels = Vec::new();
    let mut field = Some(0);
    let mut groups = Vec::new();
    let mut in_default = false;
    let mut generic_end = 0;
    let mut quoted = false;
    let mut escaped = false;
    let mut previous = '(';
    for (offset, ch) in arguments.char_indices() {
        let arrow = previous == '-';
        previous = ch;
        if offset < generic_end {
            continue;
        }
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
            continue;
        }
        // Ignore colons and commas in types and default values. Only the first
        // top-level colon of each parameter introduces an external label.
        match ch {
            '"' => quoted = true,
            '(' => groups.push(')'),
            '[' => groups.push(']'),
            '{' => groups.push('}'),
            '<' if field.is_none() && !in_default => groups.push('>'),
            '<' if in_default && groups.is_empty() => {
                if let Some(end) = default_generic_end(arguments, offset) {
                    generic_end = end;
                }
            }
            ')' | ']' | '}' | '>' if groups.last() == Some(&ch) && !(ch == '>' && arrow) => {
                groups.pop();
            }
            ')' if groups.is_empty() => {
                return field
                    .is_none_or(|start| arguments[start..offset].trim().is_empty())
                    .then_some((labels, true));
            }
            ',' if groups.is_empty() => {
                field = Some(offset + 1);
                in_default = false;
            }
            '=' if groups.is_empty() && field.is_none() => in_default = true,
            ':' if groups.is_empty() => {
                if let Some(start) = field.take() {
                    labels.push(external_label(&arguments[start..offset], subscript)?);
                }
            }
            _ => {}
        }
    }
    // An incomplete signature such as `perform(task` can still name a label.
    if let Some(partial) = field.map(|start| &arguments[start..]) {
        labels.extend(external_label(partial, subscript));
    }
    Some((labels, false))
}

pub(super) fn declaration<'tree>(
    root: Node<'tree>,
    source: &str,
    symbol: &Symbol,
) -> Option<Node<'tree>> {
    // The symbol's start may include attributes or docs; its end is the end
    // of the declaration node. Start on its last byte, not the next sibling.
    let row = symbol.range.end_line as usize;
    let col = symbol.range.end_col as usize;
    let end = Point::new(row, col);
    let leaf = root.descendant_for_point_range(Point::new(row, col.checked_sub(1)?), end)?;
    std::iter::successors(Some(leaf), Node::parent)
        .take_while(|node| node.end_position() == end)
        .find(|node| {
            // The grammar's `name` field on a subscript holds a type, not the
            // declaration's name; a subscript is named by its keyword.
            let name = match node.kind() {
                "subscript_declaration" => keyword(*node),
                "function_declaration" | "protocol_function_declaration" | "init_declaration" => {
                    node.child_by_field_name("name").or_else(|| keyword(*node))
                }
                _ => None,
            };
            name.is_some_and(|name| node_text(source, &name) == symbol.name)
        })
}

fn keyword(declaration: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = declaration.walk();
    let result = declaration
        .children(&mut cursor)
        .find(|node| matches!(node.kind(), "func" | "init" | "subscript"));
    result
}

pub(super) fn matches_signature_prefix(source: &str, declaration: Node<'_>, prefix: &str) -> bool {
    let mut cursor = declaration.walk();
    let mut children = declaration.children(&mut cursor);
    let Some(open) = children.find(|node| node.kind() == "(") else {
        return false;
    };
    let Some(close) = children.find(|node| node.kind() == ")") else {
        return false;
    };
    source[open.end_byte()..close.end_byte()]
        .trim_start()
        .starts_with(prefix)
}

fn parameter_label<'a>(source: &'a str, param: Node<'_>, subscript: bool) -> Option<&'a str> {
    match param.child_by_field_name("external_name") {
        Some(name) => Some(node_text(source, &name).trim_matches('`')),
        // A subscript parameter needs an explicit external label.
        None if subscript => Some("_"),
        None => param
            .child_by_field_name("name")
            .map(|name| node_text(source, &name).trim_matches('`')),
    }
}

pub(super) fn format_selector(source: &str, declaration: Node<'_>, name: &str) -> Option<String> {
    let mut selector = format!("{name}(");
    let mut cursor = declaration.walk();
    let subscript = declaration.kind() == "subscript_declaration";
    for param in declaration
        .named_children(&mut cursor)
        .filter(|node| node.kind() == "parameter")
    {
        selector.push_str(parameter_label(source, param, subscript)?);
        selector.push(':');
    }
    selector.push(')');
    Some(selector)
}

impl Arguments<'_> {
    pub(super) fn allows_base_fallback(&self) -> bool {
        self.closed && !self.canonical
    }

    pub(super) fn is_empty_prefix(&self) -> bool {
        !self.closed && self.labels.is_empty()
    }

    pub(super) fn matches(&self, source: &str, declaration: Node<'_>) -> bool {
        let mut cursor = declaration.walk();
        let subscript = declaration.kind() == "subscript_declaration";
        let mut parameters = declaration
            .named_children(&mut cursor)
            .filter(|node| node.kind() == "parameter")
            .map(|param| parameter_label(source, param, subscript));
        self.labels
            .iter()
            .all(|label| parameters.next() == Some(Some(*label)))
            && (!self.closed || parameters.next().is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_selector;

    fn split_selector(query: &str) -> Option<(&str, &str)> {
        let (name, arguments) = query.split_once('(')?;
        let name = name.trim_end();
        (!name.is_empty()).then_some((name, arguments))
    }

    fn assert_closed_labels(query: &str, expected: &[&str]) {
        let (name, text) = split_selector(query).unwrap_or_else(|| panic!("{query}"));
        let arguments = parse_selector(name, text).unwrap_or_else(|| panic!("{query}"));
        assert_eq!(arguments.labels, expected, "{query}");
        assert!(arguments.closed, "{query}");
    }

    #[test]
    fn zoom_swift_partial_subscript_uses_declaration_labels() {
        for (text, labels) in [
            ("index", vec!["_"]),
            ("row row: Int, column", vec!["row", "_"]),
        ] {
            let arguments = parse_selector("Grid::subscript", text).unwrap();
            assert_eq!(arguments.labels, labels, "{text}");
            assert!(!arguments.closed, "{text}");
        }
    }

    #[test]
    fn zoom_swift_default_comparisons_keep_later_labels() {
        for expression in ["1 < 2", "a<b", "(a<b)", "a<=b", "a < b ? true : false"] {
            let query = format!("select(value: Bool = {expression}, limit: Int)");
            assert_closed_labels(&query, &["value", "limit"]);
        }
        assert_closed_labels(
            "select(value: Bool = a<b, fallback: Bool = a>b)",
            &["value", "fallback"],
        );
    }

    #[test]
    fn zoom_swift_closure_arrow_does_not_close_generic_type() {
        assert_closed_labels(
            "select(handler: Pair<(Int) -> Bool, Error>, limit: Int)",
            &["handler", "limit"],
        );
    }

    #[test]
    fn zoom_swift_nested_generic_type_keeps_later_labels() {
        assert_closed_labels(
            "select(value: Outer<Inner<Int, String>, Bool>, limit: Int)",
            &["value", "limit"],
        );
    }

    #[test]
    fn zoom_swift_specialized_defaults_keep_later_labels() {
        for expression in [
            "Dictionary<String, Int>()",
            "Container<Result<(Int) -> Bool, Error>, [Int: Int]>.value",
        ] {
            let query = format!("select(value: Value = {expression}, limit: Int)");
            assert_closed_labels(&query, &["value", "limit"]);
        }
    }
}
