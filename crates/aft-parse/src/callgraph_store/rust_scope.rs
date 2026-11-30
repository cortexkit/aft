//! Module-scope type bindings used by Rust dispatch through glob imports.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tree_sitter::Node;

use super::{rust_literal_macros, FileCallData, RawRef, ResolverIndex};
use crate::symbols::SymbolKind;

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

pub(super) fn inline_segments<'a>(data: &FileCallData, raw: &'a RawRef) -> Vec<&'a str> {
    let Some(caller) = raw.caller_symbol.as_deref() else {
        return Vec::new();
    };
    let mut scope = caller.split("::").collect::<Vec<_>>();
    scope.pop();
    if data
        .symbol_metadata
        .get(caller)
        .is_some_and(|meta| meta.kind == SymbolKind::Method)
    {
        scope.pop();
    }
    // Scoped names include enclosing functions and impl owners. Only the
    // inline module prefix changes the meaning of self and super.
    if let Some(position) = (0..scope.len()).find(|&position| {
        data.symbol_metadata
            .contains_key(&scope[..=position].join("::"))
    }) {
        scope.truncate(position);
    }
    scope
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
        let mut file = index
            .rust_crate_root_file(&from.file)
            .or_else(|| super::rust_file_for_segments(index, &from.file, &[]))?;
        let mut consumed = 0;
        // The ordinary module table includes `use` paths as well as `mod`
        // declarations. A use answer alone can turn an external crate into a
        // fictional child module, even one pointing back to this same file.
        // Each real out-of-line hop must also name this declaring parent.
        for segment in &segments {
            let Some(child) = index.module_target(&file, segment) else {
                break;
            };
            if !index
                .module_parent(&child)
                .is_some_and(|(parent, name)| parent == file && name == *segment)
            {
                break;
            }
            file = child;
            consumed += 1;
        }
        let inline = segments[consumed..].join("::");
        (inline.is_empty() || index.rust_scope_globs(&file, &inline).is_some()).then_some(Self {
            file,
            inline,
            segments,
        })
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

/// Extend a failed Rust type lookup through module globs. An existing answer
/// stays in place unless a declaration or named import in this module proves
/// that a different type shadows it.
pub(super) fn bind(
    index: &impl ResolverIndex,
    scopes: Option<&Scopes>,
    file: &str,
    name: &str,
    data: &FileCallData,
    raw: &RawRef,
    legacy: Option<Target>,
) -> Option<Target> {
    let Some(scopes) = scopes else {
        return legacy;
    };
    if name.starts_with('@')
        || name.contains("::")
        || !scopes.modules.values().any(|m| !m.globs.is_empty())
    {
        return legacy;
    }
    let inline_segments = inline_segments(data, raw);
    let inline = inline_segments.join("::");
    let Some(module) = scopes.modules.get(&inline) else {
        return legacy;
    };
    if module.globs.is_empty() {
        return legacy;
    }
    if legacy.is_some() && !module.names.contains_key(name) {
        return legacy;
    }
    let mut segments = index.rust_caller_module_segments(file);
    segments.extend(inline_segments.into_iter().map(str::to_string));
    let location = Location {
        file: file.to_string(),
        inline,
        segments,
    };
    let target = if legacy.is_some() {
        explicit_type(index, &location, name, module)
    } else {
        resolve(index, &location, name, module)
    };
    let target = target.filter(|(file, symbol)| index.node_for_symbol(file, symbol).is_some());
    if let (Some(old), Some(new)) = (&legacy, &target) {
        // A function- or block-local named import can shadow a declaration in
        // its enclosing module. The scope surface doesn't model those blocks;
        // keep the old answer if a visible named binding agrees with it.
        if old != new
            && data.import_block.imports.iter().any(|import| {
                let path = super::rust_use_body(&import.raw_text).unwrap_or(&import.module_path);
                !path.contains('*')
                    && super::rust_import_is_visible_to_call(import, raw)
                    && super::rust_target_for_use(index, file, import, name, data, raw).as_ref()
                        == Some(old)
            })
        {
            return legacy;
        }
    }
    target.or(legacy)
}

fn explicit_type(
    index: &impl ResolverIndex,
    location: &Location,
    name: &str,
    module: &Module,
) -> Option<Target> {
    let local = module.names.get(name)?;
    if local.declarations.len() == 1 {
        return Some((location.file.clone(), scoped(&location.inline, name)));
    }
    if !local.declarations.is_empty() {
        return None;
    }
    let [import] = local.imports.as_slice() else {
        return None;
    };
    let (path, requested) = import.path.rsplit_once("::")?;
    let target = location.import_module(index, path)?;
    let answer = index.rust_scope_name(&target.file, &target.inline, requested)?;
    let [visibility] = answer.declarations.as_slice() else {
        return None;
    };
    visible(visibility, &target.segments, &location.segments)
        .then(|| (target.file, scoped(&target.inline, requested)))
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
    // A dense re-export graph can make even a cycle-free lookup large. A
    // partial walk cannot prove uniqueness, so exhaustion is a miss.
    const MAX_SCOPE_VISITS: usize = 256;
    while let Some((location, name, mut reader)) = pending.pop() {
        if reader.starts_with(&location.segments) {
            reader.clone_from(&location.segments);
        }
        if !seen.insert((location.clone(), name.clone(), reader.clone())) {
            continue;
        }
        if seen.len() > MAX_SCOPE_VISITS {
            return None;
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
                if hits.len() > 1 {
                    return None;
                }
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
