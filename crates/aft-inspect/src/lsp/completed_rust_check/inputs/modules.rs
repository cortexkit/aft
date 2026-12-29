use super::{arguments, expired, tokens, Token};
use aft_base::network_share::join_from_file;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Instant;
use tree_sitter::Node;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) enum Module {
    Default(PathBuf),
    Path {
        scope: PathBuf,
        paths: Vec<String>,
    },
    Conditional {
        default: PathBuf,
        paths: Vec<String>,
    },
}

// Match only possible attribute starts before paying for a syntax tree. A
// comment can separate the tokens, so let the parser decide those cases.
pub(super) fn might_have_path_attribute(text: &str) -> bool {
    text.contains("path")
        && text.match_indices('#').any(|(index, _)| {
            let rest = text[index + 1..].trim_start();
            let rest = rest.strip_prefix('!').map_or(rest, str::trim_start);
            if rest.starts_with('/') {
                return true;
            }
            rest.strip_prefix('[').is_some_and(|rest| {
                let rest = rest.trim_start();
                let rest = rest.strip_prefix("r#").unwrap_or(rest);
                rest.starts_with("path") || rest.starts_with("cfg_attr") || rest.starts_with('/')
            })
        })
}

fn attribute_name(attr: &[Token]) -> Option<&str> {
    let Token::Text(name) = attr.first()? else {
        return None;
    };
    Some(name.strip_prefix("r#").unwrap_or(name))
}

fn attribute_paths(attr: &[Token], paths: &mut Vec<String>, deadline: Instant) -> Option<bool> {
    expired(deadline)?;
    match attribute_name(attr) {
        Some("path") => match attr {
            [_, equals, Token::Literal(path)] if equals.text("=") => {
                paths.push(path.clone());
                Some(true)
            }
            _ => None,
        },
        Some("cfg_attr") => {
            let [_, Token::Group(args)] = attr else {
                return None;
            };
            for arg in arguments(args, deadline)?.into_iter().skip(1) {
                attribute_paths(arg, paths, deadline)?;
            }
            Some(false)
        }
        _ => Some(false),
    }
}

pub(super) fn has_path_attribute(attr: &[Token], deadline: Instant) -> bool {
    let mut paths = Vec::new();
    attribute_paths(attr, &mut paths, deadline).is_none() || !paths.is_empty()
}

pub(super) fn attribute_tokens(
    node: Node<'_>,
    bytes: &[u8],
    deadline: Instant,
) -> Option<Vec<Token>> {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        expired(deadline)?;
        if child.kind() == "attribute" {
            return tokens(child, bytes, deadline);
        }
    }
    None
}

fn name<'a>(node: Node<'_>, bytes: &'a [u8]) -> Option<&'a str> {
    let name = node.child_by_field_name("name")?.utf8_text(bytes).ok()?;
    Some(name.strip_prefix("r#").unwrap_or(name))
}

pub(super) fn declaration(
    node: Node<'_>,
    bytes: &[u8],
    deadline: Instant,
) -> Option<Option<Module>> {
    let mut required = false;
    let mut paths = Vec::new();
    let mut sibling = node.prev_named_sibling();
    while let Some(attr) = sibling {
        expired(deadline)?;
        match attr.kind() {
            "attribute_item" => {
                let attr = attribute_tokens(attr, bytes, deadline)?;
                required |= attribute_paths(&attr, &mut paths, deadline)?;
            }
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        sibling = attr.prev_named_sibling();
    }
    let inline = node.child_by_field_name("body").is_some();
    if inline && !paths.is_empty() {
        // A path on the inline module itself can rebase all of its children.
        return None;
    }
    if inline {
        return Some(None);
    }
    let mut parts = vec![name(node, bytes)?];
    let mut parent = node.parent();
    while let Some(node) = parent {
        expired(deadline)?;
        if node.kind() == "mod_item" {
            parts.push(name(node, bytes)?);
        }
        parent = node.parent();
    }
    let default: PathBuf = parts.into_iter().rev().collect();
    Some(Some(if required {
        Module::Path {
            scope: default.parent()?.into(),
            paths,
        }
    } else if paths.is_empty() {
        Module::Default(default)
    } else {
        Module::Conditional { default, paths }
    }))
}

// A source can be both a path-selected module (or a crate root) and a
// conventional module. Without a Cargo target and cfg graph, cover both
// possible directories for its ordinary submodules.
fn module_dirs(source: &Path) -> impl Iterator<Item = PathBuf> {
    source.parent().map(Path::to_path_buf).into_iter().chain(
        (source.file_name().is_some_and(|name| name != "mod.rs"))
            .then(|| source.with_extension("")),
    )
}

/// `None` when the written path leads to a network folder that nobody chose.
pub(super) fn explicit_paths(source: &Path, scope: &Path, path: &str) -> Option<Vec<PathBuf>> {
    if scope.as_os_str().is_empty() {
        return source
            .parent()
            .map(|parent| join_from_file(parent, path))
            .into_iter()
            .collect();
    }
    module_dirs(source)
        .map(|dir| join_from_file(&dir.join(scope), path))
        .collect()
}

pub(super) fn default_paths<'a>(
    source: &'a Path,
    relative: &'a Path,
) -> impl Iterator<Item = PathBuf> + 'a {
    module_dirs(source)
        .map(move |dir| dir.join(relative))
        .flat_map(|stem| [stem.with_extension("rs"), stem.join("mod.rs")])
}
