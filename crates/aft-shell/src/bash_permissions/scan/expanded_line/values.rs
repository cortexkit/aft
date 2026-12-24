//! What a line itself gives to its variables, for words that use them beside
//! a wildcard or braces.

use std::collections::HashMap;

use tree_sitter::Node;

use super::super::{home_words, node_text};
use super::words::{self, Budget, Reading, Setting};
use crate::bash_parse::decode_literal_word;

/// Readings of one word with the values below.
const MAX_READINGS: usize = 64;

#[derive(Default)]
struct Given {
    values: Vec<String>,
    /// Whether the variable may also hold something else.
    more: bool,
}

/// One value for each variable in it; the others aren't known.
pub(super) type Known = HashMap<String, String>;

#[derive(Default)]
pub(in crate::bash_permissions::scan) struct Values(HashMap<String, Given>);

impl Values {
    pub(in crate::bash_permissions::scan) fn of(root: Node<'_>, source: &str) -> Self {
        let nodes = super::super::super::heredoc::preorder(root);
        let runs_more = nodes.iter().any(|node| match node.kind() {
            "function_definition" | "declaration_command" | "unset_command" => true,
            "command" => node
                .child_by_field_name("name")
                .and_then(|name| decode_literal_word(node_text(source, name)))
                .is_none_or(|head| home_words::MAY_CHANGE_HOME.contains(&head.as_str())),
            _ => false,
        });
        let mut found = Self::default();
        for &node in &nodes {
            let (name, raws, seen) = match node.kind() {
                "variable_assignment" => {
                    let Some(name) = node.child_by_field_name("name") else {
                        continue;
                    };
                    let value = node.child_by_field_name("value");
                    let text = node_text(source, node);
                    let plain = name.kind() == "variable_name"
                        && text[name.byte_range().len()..].starts_with('=')
                        && node.parent().is_some_and(|parent| {
                            parent.kind() == "program"
                                || (parent.kind() == "list"
                                    && parent.child(0) == Some(node)
                                    && parent.parent().is_some_and(|up| up.kind() == "program"))
                        });
                    let raws = vec![value.map_or("", |value| node_text(source, value))];
                    (name, raws, plain.then_some(node.end_byte()..source.len()))
                }
                "for_statement" => {
                    let Some(name) = node.child_by_field_name("variable") else {
                        continue;
                    };
                    let mut cursor = node.walk();
                    let raws = node
                        .children_by_field_name("value", &mut cursor)
                        .map(|value| node_text(source, value))
                        .collect();
                    let body = node.child_by_field_name("body");
                    (name, raws, body.map(|body| body.byte_range()))
                }
                _ => continue,
            };
            let text = node_text(source, name);
            // Every use of the variable must come after this value.
            let known = seen.filter(|seen| {
                !runs_more
                    && nodes.iter().all(|other| {
                        other.kind() != "variable_name"
                            || other.id() == name.id()
                            || node_text(source, *other) != text
                            || seen.contains(&other.start_byte())
                            || other
                                .parent()
                                .is_some_and(|parent| parent.kind() == "variable_assignment")
                    })
            });
            let given = found.0.entry(text.to_owned()).or_default();
            given.more |= known.is_none();
            for raw in raws {
                match literal(raw) {
                    Some(values) => given.values.extend(values),
                    None => given.more = true,
                }
            }
        }
        found
    }

    /// The values that the variables in `raw` may have together.
    pub(super) fn readings(&self, raw: &str) -> Vec<Known> {
        let mut readings = vec![Known::new()];
        for (name, given) in &self.0 {
            let used = raw.contains(&format!("${name}")) || raw.contains(&format!("${{{name}}}"));
            if !used && !(name == "HOME" && raw.starts_with('~')) {
                continue;
            }
            let mut next = Vec::new();
            for reading in &readings {
                if given.more {
                    next.push(reading.clone());
                }
                for value in &given.values {
                    let mut reading = reading.clone();
                    reading.insert(name.clone(), value.clone());
                    next.push(reading);
                }
            }
            if next.len() > MAX_READINGS {
                return vec![Known::new()];
            }
            readings = next;
        }
        readings
    }
}

fn literal(raw: &str) -> Option<Vec<String>> {
    if raw.is_empty() {
        return Some(vec![String::new()]);
    }
    if let Some(text) = decode_literal_word(raw) {
        return Some(vec![text]);
    }
    if raw.contains(['*', '?', '[']) {
        return None;
    }
    let home = std::env::var("HOME").ok();
    let setting = Setting {
        cwd: None,
        home: home.as_deref().map(|home| home.trim_end_matches('/')),
        pwd: None,
        braces: true,
        reading: Reading::Exact,
    };
    words::expand(raw, &setting, &mut Budget::new()).map(|found| found.words)
}
