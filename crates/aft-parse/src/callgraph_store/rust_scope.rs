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
    conditional: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Name {
    declarations: Vec<Declaration>,
    imports: Vec<Import>,
    conditional: bool,
    conditional_mod: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Declaration {
    visibility: String,
    literal: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Import {
    path: String,
    visibility: String,
    conditional: bool,
}

/// Scope membership and the size of its glob list, without copying the list.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModuleInfo {
    conditional: bool,
    globs: usize,
}

aft_store::heap_bytes_of_fields!(Scopes { modules });
aft_store::heap_bytes_of_fields!(Module {
    names,
    globs,
    conditional
});
aft_store::heap_bytes_of_fields!(Name {
    declarations,
    imports,
    conditional,
    conditional_mod,
});
aft_store::heap_bytes_of_fields!(Declaration {
    visibility,
    literal
});
aft_store::heap_bytes_of_fields!(Import {
    path,
    visibility,
    conditional
});

impl Module {
    fn info(&self) -> ModuleInfo {
        ModuleInfo {
            conditional: self.conditional,
            globs: self.globs.len(),
        }
    }
}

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

    pub(super) fn module(&self, name: &str) -> Option<ModuleInfo> {
        self.modules.get(name).map(Module::info)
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
    generated: &[rust_literal_macros::Declaration],
) -> Option<Arc<Scopes>> {
    let mut scopes = Scopes::default();
    let mut pending = vec![(root, String::new(), false)];
    while let Some((body, scope, conditional)) = pending.pop() {
        let mut module = Module {
            conditional: conditional || rust_literal_macros::inner_cfg(body, source),
            ..Module::default()
        };
        let mut guarded = false;
        for item in body.named_children(&mut body.walk()) {
            match item.kind() {
                "attribute_item" => {
                    guarded |= rust_literal_macros::is_cfg(item, source);
                    continue;
                }
                "line_comment" | "block_comment" | "inner_attribute_item" => continue,
                _ => {}
            }
            let conditional = std::mem::take(&mut guarded);
            match item.kind() {
                "mod_item" => {
                    if let Some(name) = item.child_by_field_name("name") {
                        let name = text(source, name);
                        if conditional {
                            let child = module.names.entry(name.into()).or_default();
                            child.conditional_mod = true;
                            child.conditional = true;
                        }
                        if let Some(body) = item.child_by_field_name("body") {
                            pending.push((
                                body,
                                scoped(&scope, name),
                                conditional || module.conditional,
                            ));
                        }
                    }
                }
                "struct_item" | "enum_item" | "union_item" | "trait_item" | "type_item" => {
                    if let Some(name) = item.child_by_field_name("name") {
                        let entry = module.names.entry(text(source, name).into()).or_default();
                        entry.conditional |= conditional;
                        if !conditional {
                            entry.declarations.push(Declaration {
                                visibility: visibility(source, item),
                                literal: false,
                            });
                        }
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
                                conditional,
                            });
                        } else if let Some(name) = (!alias.is_empty())
                            .then_some(alias)
                            .or_else(|| path.rsplit("::").next())
                        {
                            if !name.is_empty() && name != "_" {
                                let entry = module.names.entry(name.into()).or_default();
                                entry.conditional |= conditional;
                                if !conditional {
                                    entry.imports.push(Import {
                                        path: path.clone(),
                                        visibility: visibility.clone(),
                                        conditional: false,
                                    });
                                }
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
        scopes
            .modules
            .entry(item.module.clone())
            .or_default()
            .names
            .entry(item.name.clone())
            .or_default()
            .declarations
            .push(Declaration {
                visibility: item.visibility.clone(),
                literal: true,
            });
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

// No partial results may escape an uncertain or over-budget proof.
type Search<T> = Result<Option<T>, ()>;

struct Budget(usize);

impl Budget {
    fn edges(&mut self, count: usize) -> Result<(), ()> {
        self.0 = self.0.checked_sub(count).ok_or(())?;
        Ok(())
    }
}

impl Location {
    fn locate(
        index: &impl ResolverIndex,
        from: &Self,
        segments: Vec<String>,
        budget: &mut Budget,
    ) -> Search<Self> {
        let Some(mut file) = index
            .rust_crate_root_file(&from.file)
            .or_else(|| super::rust_file_for_segments(index, &from.file, &[]))
        else {
            return Ok(None);
        };
        let mut inline = String::new();
        // The ordinary module table includes `use` paths as well as `mod`
        // declarations. A use answer alone can turn an external crate into a
        // fictional child module, even one pointing back to this same file.
        // Each real out-of-line hop must also name this declaring parent.
        for segment in &segments {
            budget.edges(1)?;
            if index
                .rust_scope_name(&file, &inline, segment)
                .is_some_and(|name| name.conditional_mod)
            {
                return Err(());
            }
            let next_inline = scoped(&inline, segment);
            if let Some(info) = index.rust_scope_module(&file, &next_inline) {
                if info.conditional {
                    return Err(());
                }
                inline = next_inline;
                continue;
            }
            // The file-wide module table does not identify which inline
            // module declares an out-of-line child (including #[path] children).
            if !inline.is_empty() {
                return Ok(None);
            }
            let Some(child) = index.module_target(&file, segment) else {
                return Ok(None);
            };
            if !index
                .module_parent(&child)
                .is_some_and(|(parent, name)| parent == file && name == *segment)
            {
                return Ok(None);
            }
            file = child;
        }
        Ok(Some(Self {
            file,
            inline,
            segments,
        }))
    }

    fn import_module(
        &self,
        index: &impl ResolverIndex,
        path: &str,
        budget: &mut Budget,
    ) -> Search<Self> {
        let path = path.split("::").collect::<Vec<_>>();
        let Some(&first) = path.first() else {
            return Ok(None);
        };
        if first.is_empty() {
            return Ok(None);
        }
        let segments = if matches!(first, "crate" | "self" | "super") {
            let Some(segments) = super::rust_resolve_segments_from(self.segments.clone(), &path)
            else {
                return Ok(None);
            };
            segments
        } else {
            // The first component can be a named module import in this scope.
            // Do not use workspace-crate lookup for a scope walk.
            let named = index
                .rust_scope_name(&self.file, &self.inline, first)
                .unwrap_or_default();
            if named.conditional {
                return Err(());
            }
            match named.imports.as_slice() {
                [alias] => {
                    let alias = alias.path.split("::").collect::<Vec<_>>();
                    if !matches!(alias.first().copied(), Some("crate" | "self" | "super")) {
                        return Ok(None);
                    }
                    let Some(mut segments) =
                        super::rust_resolve_segments_from(self.segments.clone(), &alias)
                    else {
                        return Ok(None);
                    };
                    segments.extend(path[1..].iter().map(|part| (*part).to_string()));
                    segments
                }
                [] => self
                    .segments
                    .iter()
                    .cloned()
                    .chain(path.iter().map(|part| (*part).to_string()))
                    .collect(),
                _ => return Ok(None),
            }
        };
        Self::locate(index, self, segments, budget)
    }
}

type Target = (String, String);

const LITERAL_PREFIX: &str = "@rust-literal:";

pub(super) fn literal_symbol(symbol: &str) -> Option<&str> {
    symbol.strip_prefix(LITERAL_PREFIX)
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Proof {
    target: Target,
    literal: bool,
}

impl Proof {
    fn new(location: &Location, name: &str, declaration: &Declaration) -> Self {
        Self {
            target: (location.file.clone(), scoped(&location.inline, name)),
            literal: declaration.literal,
        }
    }

    fn scope_target(self, index: &impl ResolverIndex) -> Option<Target> {
        if self.literal {
            let (file, symbol) = self.target;
            Some((file, format!("{LITERAL_PREFIX}{symbol}")))
        } else {
            index
                .node_for_symbol(&self.target.0, &self.target.1)
                .map(|_| self.target)
        }
    }
}

pub(super) struct Binding {
    pub legacy: Option<Target>,
    pub scope: Option<Target>,
}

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
    hint: Option<&Target>,
    legacy: Option<Target>,
) -> Binding {
    let mut binding = Binding {
        legacy,
        scope: None,
    };
    if name.starts_with('@') {
        return binding;
    }
    let inline_segments = inline_segments(data, raw);
    let inline = inline_segments.join("::");
    let module = scopes.and_then(|scopes| scopes.modules.get(&inline));
    let local = module.and_then(|module| module.names.get(name));
    if module.is_some_and(|m| m.conditional) || local.is_some_and(|n| n.conditional) {
        return binding;
    }
    let globs = module.is_some_and(|m| !m.globs.is_empty());
    if let Some(old) = &binding.legacy {
        if local.is_some_and(|local| {
            local.declarations.len() == 1
                && !local.declarations[0].literal
                && (!globs || (old.0 == file && old.1 == scoped(&inline, name)))
        }) {
            return binding;
        }
    }
    if binding.legacy.is_some() && local.is_none() && hint.is_none_or(|(target, _)| target != file)
    {
        return binding;
    }
    if binding.legacy.is_none()
        && !globs
        && local.is_none()
        && hint.is_none()
        && !name.contains("::")
    {
        return binding;
    }
    let mut segments = index.rust_caller_module_segments(file);
    segments.extend(inline_segments.into_iter().map(str::to_string));
    let location = Location {
        file: file.to_string(),
        inline,
        segments,
    };
    let mut budget = Budget(4096);
    let proof = if binding.legacy.is_some() {
        local.map_or(Ok(None), |local| {
            explicit_type(index, &location, name, local, &mut budget)
        })
    } else if let Some((path, member)) = name.rsplit_once("::") {
        location
            .import_module(index, path, &mut budget)
            .and_then(|target| {
                if let Some(target) = target {
                    resolve(
                        index,
                        &target,
                        member,
                        None,
                        Some(&location.segments),
                        false,
                        &mut budget,
                    )
                } else {
                    Ok(None)
                }
            })
    } else if globs || local.is_some() {
        resolve(
            index,
            &location,
            name,
            module,
            Some(&location.segments),
            globs,
            &mut budget,
        )
    } else {
        Ok(None)
    };
    let proof = match proof {
        Err(()) => return binding,
        Ok(proof) => proof,
    };
    let proof = if proof.is_none() {
        hint.and_then(|hint| literal_at_hint(index, &location, hint, &mut budget))
    } else {
        proof
    };
    let Some(proof) = proof else {
        return binding;
    };
    if Location::locate(index, &location, location.segments.clone(), &mut budget).is_err() {
        return binding;
    }
    if proof.literal {
        binding.scope = proof.scope_target(index);
        return binding;
    }
    if !globs {
        return binding;
    }
    let Some(target) = proof.scope_target(index) else {
        return binding;
    };
    if let Some(old) = &binding.legacy {
        // A function- or block-local named import can shadow a declaration in
        // its enclosing module. The stored scope data doesn't model blocks;
        // keep the old answer when a named import can account for it.
        if *old != target
            && data.import_block.imports.iter().any(|import| {
                let path = super::rust_use_body(&import.raw_text).unwrap_or(&import.module_path);
                !path.contains('*')
                    && super::rust_import_is_visible_to_call(import, raw)
                    && super::rust_target_for_use(index, file, import, name, data, raw).as_ref()
                        == Some(old)
            })
        {
            return binding;
        }
        binding.legacy = Some(target);
    } else {
        binding.scope = Some(target);
    }
    binding
}

fn explicit_type(
    index: &impl ResolverIndex,
    location: &Location,
    name: &str,
    local: &Name,
    budget: &mut Budget,
) -> Search<Proof> {
    if local.conditional {
        return Err(());
    }
    if let [decl] = local.declarations.as_slice() {
        return Ok(Some(Proof::new(location, name, decl)));
    }
    if !local.declarations.is_empty() {
        return Ok(None);
    }
    let [import] = local.imports.as_slice() else {
        return Ok(None);
    };
    let Some((path, requested)) = import.path.rsplit_once("::") else {
        return Ok(None);
    };
    let Some(target) = location.import_module(index, path, budget)? else {
        return Ok(None);
    };
    let Some(answer) = index.rust_scope_name(&target.file, &target.inline, requested) else {
        return Ok(None);
    };
    if answer.conditional {
        return Err(());
    }
    let [decl] = answer.declarations.as_slice() else {
        return Ok(None);
    };
    Ok(
        visible(&decl.visibility, &target.segments, &location.segments)
            .then(|| Proof::new(&target, requested, decl)),
    )
}

fn resolve(
    index: &impl ResolverIndex,
    root: &Location,
    name: &str,
    root_scope: Option<&Module>,
    original: Option<&[String]>,
    follow_globs: bool,
    budget: &mut Budget,
) -> Search<Proof> {
    // Each lookup contributes its declared type, named imports, or globs, in
    // that order. Union the reachable declaration identities; visiting each
    // lookup once also handles cycles with an exit to a real declaration.
    let mut seen = HashSet::new();
    let mut hits = BTreeSet::new();
    let mut pending = Vec::new();
    // A dense re-export graph can make even a cycle-free lookup large. A
    // partial walk cannot prove uniqueness, so exhaustion is a miss.
    const MAX_SCOPE_VISITS: usize = 256;
    let mut enqueue =
        |pending: &mut Vec<_>, target: Location, name: String, mut reader: Vec<String>| {
            if reader.starts_with(&target.segments) {
                reader.clone_from(&target.segments);
            }
            let state = (target, name, reader);
            if seen.insert(state.clone()) {
                if seen.len() > MAX_SCOPE_VISITS {
                    return Err(());
                }
                pending.push(state);
            }
            Ok(())
        };
    enqueue(
        &mut pending,
        root.clone(),
        name.into(),
        original.unwrap_or(&root.segments).to_vec(),
    )?;
    while let Some((location, name, reader)) = pending.pop() {
        let here = root_scope.filter(|_| location == *root);
        let info = here
            .map(Module::info)
            .or_else(|| index.rust_scope_module(&location.file, &location.inline));
        if info.is_some_and(|info| info.conditional) {
            return Err(());
        }
        let local = here
            .map_or_else(
                || index.rust_scope_name(&location.file, &location.inline, &name),
                |here| here.names.get(&name).cloned(),
            )
            .unwrap_or_default();
        if local.conditional {
            return Err(());
        }
        let visible_to_readers = |visibility: &str| {
            visible(visibility, &location.segments, &reader)
                && original.map_or(visibility == "pub", |reader| {
                    visible(visibility, &location.segments, reader)
                })
        };
        if !local.declarations.is_empty() {
            if let [decl] = local.declarations.as_slice() {
                if visible_to_readers(&decl.visibility) {
                    hits.insert(Proof::new(&location, &name, decl));
                    if hits.len() > 1 {
                        return Ok(None);
                    }
                }
            }
            continue;
        }
        if !local.imports.is_empty() {
            budget.edges(local.imports.len())?;
            for import in local.imports {
                if !visible_to_readers(&import.visibility) {
                    continue;
                }
                if let Some((path, requested)) = import.path.rsplit_once("::") {
                    if let Some(target) = location.import_module(index, path, budget)? {
                        enqueue(
                            &mut pending,
                            target,
                            requested.to_string(),
                            location.segments.clone(),
                        )?;
                    }
                }
            }
            continue;
        }
        if let Some(info) = info.filter(|info| follow_globs && info.globs != 0) {
            // Check the edge count before fetching a possibly very large list.
            budget.edges(info.globs)?;
            let fetched;
            let globs = if let Some(here) = here {
                &here.globs
            } else {
                fetched = index
                    .rust_scope_globs(&location.file, &location.inline)
                    .unwrap_or_default();
                &fetched
            };
            for import in globs {
                if visible_to_readers(&import.visibility) {
                    if import.conditional {
                        return Err(());
                    }
                    if let Some(target) = location.import_module(index, &import.path, budget)? {
                        enqueue(
                            &mut pending,
                            target,
                            name.clone(),
                            location.segments.clone(),
                        )?;
                    }
                }
            }
        }
    }
    Ok(hits.into_iter().next())
}

fn literal_at_hint(
    index: &impl ResolverIndex,
    reader: &Location,
    (file, symbol): &Target,
    budget: &mut Budget,
) -> Option<Proof> {
    let (inline, name) = symbol.rsplit_once("::").unwrap_or(("", symbol));
    let mut segments = index.rust_caller_module_segments(file);
    if !inline.is_empty() {
        segments.extend(inline.split("::").map(str::to_string));
    }
    let module = Location {
        file: file.clone(),
        inline: inline.into(),
        segments,
    };
    let same_crate = file == &reader.file
        || index
            .rust_crate_root_file(file)
            .zip(index.rust_crate_root_file(&reader.file))
            .is_some_and(|(left, right)| left == right);
    Location::locate(index, &module, module.segments.clone(), budget).ok()??;
    // Explicit paths to a crate's public macro-generated declarations can
    // follow named re-exports, but cannot walk a foreign glob.
    resolve(
        index,
        &module,
        name,
        None,
        same_crate.then_some(reader.segments.as_slice()),
        false,
        budget,
    )
    .ok()?
    .filter(|proof| proof.literal)
}
