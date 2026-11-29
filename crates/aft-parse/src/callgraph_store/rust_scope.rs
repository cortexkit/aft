//! Module-scope type bindings used by Rust dispatch through glob imports.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tree_sitter::Node;

use super::{rust_literal_macros, FileCallData, RawRef, ResolverIndex};

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Scopes {
    modules: BTreeMap<String, Module>,
}

pub(super) mod shared {
    use super::*;

    pub fn serialize<S: serde::Serializer>(
        scopes: &Option<Arc<Scopes>>,
        ser: S,
    ) -> Result<S::Ok, S::Error> {
        scopes.as_deref().serialize(ser)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        de: D,
    ) -> Result<Option<Arc<Scopes>>, D::Error> {
        Option::<Scopes>::deserialize(de).map(|scopes| scopes.map(Arc::new))
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct Module {
    names: BTreeMap<String, Name>,
    globs: Vec<Import>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Name {
    declarations: Vec<String>,
    imports: Vec<Import>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Import {
    path: String,
    visibility: String,
}

aft_store::heap_bytes_of_fields!(Scopes { modules });
aft_store::heap_bytes_of_fields!(Module { names, globs });
aft_store::heap_bytes_of_fields!(Name {
    declarations,
    imports
});
aft_store::heap_bytes_of_fields!(Import { path, visibility });

impl Scopes {
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }

    pub(super) fn name(&self, module: &str, name: &str) -> Option<Name> {
        self.modules.get(module)?.names.get(name).cloned()
    }

    pub(super) fn globs(&self, module: &str) -> Option<Vec<Import>> {
        self.modules.get(module).map(|module| module.globs.clone())
    }
}

fn text<'a>(source: &'a str, node: Node<'_>) -> &'a str {
    &source[node.byte_range()]
}

fn visibility(source: &str, node: Node<'_>) -> String {
    node.named_children(&mut node.walk())
        .find(|n| n.kind() == "visibility_modifier")
        .map(|node| compact_visibility(text(source, node)))
        .unwrap_or_default()
}

fn compact_visibility(visibility: &str) -> String {
    visibility.chars().filter(|c| !c.is_whitespace()).collect()
}

pub(super) fn extract(
    source: &str,
    root: Node<'_>,
    generated: &[rust_literal_macros::Declaration<'_>],
) -> Option<Arc<Scopes>> {
    let mut scopes = Scopes::default();
    let mut pending = vec![(root, String::new())];
    while let Some((body, scope)) = pending.pop() {
        let mut module = Module::default();
        for item in body.named_children(&mut body.walk()) {
            match item.kind() {
                "mod_item" => {
                    if let (Some(name), Some(body)) = (
                        item.child_by_field_name("name"),
                        item.child_by_field_name("body"),
                    ) {
                        pending.push((body, scoped(&scope, text(source, name))));
                    }
                }
                "struct_item" | "enum_item" | "union_item" | "trait_item" | "type_item" => {
                    if let Some(name) = item.child_by_field_name("name") {
                        module
                            .names
                            .entry(text(source, name).into())
                            .or_default()
                            .declarations
                            .push(visibility(source, item));
                    }
                }
                "use_declaration" => {
                    let Some(argument) = item.child_by_field_name("argument") else {
                        continue;
                    };
                    let visibility = visibility(source, item);
                    for (path, _) in super::rust_use_leaf_paths(source, argument) {
                        let (path, alias) = path.split_once(" as ").unwrap_or((&path, ""));
                        let path = path
                            .split("::")
                            .map(str::trim)
                            .collect::<Vec<_>>()
                            .join("::");
                        if alias.is_empty() && path.ends_with("::*") {
                            module.globs.push(Import {
                                path: path.trim_end_matches("::*").into(),
                                visibility: visibility.clone(),
                            });
                        } else if let Some(name) = (!alias.is_empty())
                            .then_some(alias)
                            .or_else(|| path.rsplit("::").next())
                        {
                            if !name.is_empty() && name != "_" {
                                module
                                    .names
                                    .entry(name.into())
                                    .or_default()
                                    .imports
                                    .push(Import {
                                        path: path.clone(),
                                        visibility: visibility.clone(),
                                    });
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if !scope.is_empty() || module != Module::default() {
            scopes.modules.insert(scope, module);
        }
    }
    for item in generated {
        let (scope, name) = item
            .symbol
            .scoped_name
            .rsplit_once("::")
            .unwrap_or(("", &item.symbol.name));
        scopes
            .modules
            .entry(scope.into())
            .or_default()
            .names
            .entry(name.into())
            .or_default()
            .declarations
            .push(item.visibility.clone());
    }
    (!scopes.is_empty()).then(|| Arc::new(scopes))
}

fn scoped(module: &str, name: &str) -> String {
    if module.is_empty() {
        name.to_string()
    } else {
        format!("{module}::{name}")
    }
}

fn visible(visibility: &str, module: &[String], reader: &[String]) -> bool {
    match visibility.strip_prefix("pub").unwrap_or(visibility) {
        "(crate)" => true,
        "(super)" => reader.starts_with(&module[..module.len().saturating_sub(1)]),
        restriction if restriction.starts_with("(in") => restriction
            .strip_prefix("(in")
            .and_then(|path| path.strip_suffix(')'))
            .and_then(|path| {
                super::rust_resolve_segments_from(
                    module.to_vec(),
                    &path.split("::").collect::<Vec<_>>(),
                )
            })
            .is_some_and(|scope| module.starts_with(&scope) && reader.starts_with(&scope)),
        _ if visibility == "pub" => true,
        _ => reader.starts_with(module),
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct Location {
    file: String,
    inline: String,
    segments: Vec<String>,
}

impl Location {
    fn locate(index: &impl ResolverIndex, from: &Self, segments: Vec<String>) -> Option<Self> {
        for len in (0..=segments.len()).rev() {
            let Some(file) = super::rust_file_for_segments(index, &from.file, &segments[..len])
            else {
                continue;
            };
            let inline = segments[len..].join("::");
            if inline.is_empty() || index.rust_scope_globs(&file, &inline).is_some() {
                return Some(Self {
                    file,
                    inline,
                    segments,
                });
            }
        }
        None
    }

    fn import_module(&self, index: &impl ResolverIndex, path: &str) -> Option<Self> {
        let path = path.split("::").collect::<Vec<_>>();
        let first = *path.first()?;
        if first.is_empty() {
            return None;
        }
        let segments = if matches!(first, "crate" | "self" | "super") {
            super::rust_resolve_segments_from(self.segments.clone(), &path)?
        } else {
            // The first component can be a named module import in this scope.
            // Do not use workspace-crate lookup for a scope walk.
            let named = index
                .rust_scope_name(&self.file, &self.inline, first)
                .unwrap_or_default();
            match named.imports.as_slice() {
                [alias] => {
                    let alias = alias.path.split("::").collect::<Vec<_>>();
                    if !matches!(alias.first().copied(), Some("crate" | "self" | "super")) {
                        return None;
                    }
                    let mut segments =
                        super::rust_resolve_segments_from(self.segments.clone(), &alias)?;
                    segments.extend(path[1..].iter().map(|part| (*part).to_string()));
                    segments
                }
                [] => self
                    .segments
                    .iter()
                    .cloned()
                    .chain(path.iter().map(|part| (*part).to_string()))
                    .collect(),
                _ => return None,
            }
        };
        Self::locate(index, self, segments)
    }
}

type Target = (String, String);

/// `None` leaves the existing non-glob binding unchanged. When the module has
/// globs, `Some(None)` is a miss or ambiguity, not permission to try the first
/// matching import in source order.
pub(super) fn bind(
    index: &impl ResolverIndex,
    scopes: Option<&Scopes>,
    file: &str,
    name: &str,
    data: &FileCallData,
    raw: &RawRef,
) -> Option<Option<Target>> {
    let scopes = scopes?;
    if name.contains("::") || !scopes.modules.values().any(|m| !m.globs.is_empty()) {
        return None;
    }
    let segments = super::rust_reference_module_segments(index, file, data, raw);
    let file_segments = index.rust_caller_module_segments(file);
    let inline = segments.strip_prefix(file_segments.as_slice())?.join("::");
    let module = scopes.modules.get(&inline)?;
    if module.globs.is_empty() {
        return None;
    }
    let location = Location {
        file: file.to_string(),
        inline,
        segments,
    };
    Some(resolve(index, &location, name, module))
}

fn resolve(
    index: &impl ResolverIndex,
    root: &Location,
    name: &str,
    root_scope: &Module,
) -> Option<Target> {
    // Each lookup contributes its declared type, named imports, or globs, in
    // that order. Union the reachable declaration identities; visiting each
    // lookup once also handles cycles with an exit to a real declaration.
    let mut seen = HashSet::new();
    let mut hits = BTreeSet::new();
    let mut pending = vec![(root.clone(), name.to_string(), root.segments.clone())];
    while let Some((location, name, reader)) = pending.pop() {
        if !seen.insert((location.clone(), name.clone(), reader.clone())) {
            continue;
        }
        let local = if location == *root {
            root_scope.names.get(&name).cloned()
        } else {
            index.rust_scope_name(&location.file, &location.inline, &name)
        }
        .unwrap_or_default();
        if !local.declarations.is_empty() {
            if local.declarations.len() == 1
                && visible(&local.declarations[0], &location.segments, &reader)
            {
                hits.insert((location.file.clone(), scoped(&location.inline, &name)));
            }
            continue;
        }
        if !local.imports.is_empty() {
            for import in local.imports {
                if !visible(&import.visibility, &location.segments, &reader) {
                    continue;
                }
                if let Some((path, requested)) = import.path.rsplit_once("::") {
                    if let Some(target) = location.import_module(index, path) {
                        pending.push((target, requested.to_string(), location.segments.clone()));
                    }
                }
            }
            continue;
        }
        let globs = if location == *root {
            root_scope.globs.clone()
        } else {
            index
                .rust_scope_globs(&location.file, &location.inline)
                .unwrap_or_default()
        };
        for import in globs {
            if visible(&import.visibility, &location.segments, &reader) {
                if let Some(target) = location.import_module(index, &import.path) {
                    pending.push((target, name.clone(), location.segments.clone()));
                }
            }
        }
    }
    (hits.len() == 1).then(|| hits.into_iter().next()).flatten()
}
