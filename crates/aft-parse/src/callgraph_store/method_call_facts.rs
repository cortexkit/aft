//! What method-call resolution reads about one file: its [`FileFacts`].

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::callgraph_store::join::{
    self,
    dispatch::{
        dependency, DispatchFacts, FieldHint, MethodHint, ReturnHint, StaticFacts, TypeHint,
    },
    BlobImport, ParseBlob,
};

/// The import fields method-call resolution reads.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportFact {
    module_path: String,
    names: Vec<String>,
    default_import: Option<String>,
}

/// Everything method-call resolution reads about one file, apart from its
/// call sites. Positions are left out, so an edit that only moves code keeps
/// a file's facts, and the resolutions that read them, unchanged.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileFacts {
    pub language: String,
    #[serde(default)]
    go_package: Option<String>,
    types: Vec<TypeHint>,
    methods: Vec<MethodHint>,
    fields: Vec<FieldHint>,
    returns: Vec<ReturnHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    static_facts: Option<Box<StaticFacts>>,
    imports: Vec<ImportFact>,
    default_export_symbol: Option<String>,
    /// Target file of each resolved import, by module path.
    pub import_targets: BTreeMap<String, String>,
    /// Target file and symbol of each Rust receiver type name.
    pub type_targets: BTreeMap<String, (String, String)>,
}

#[derive(Default, PartialEq)]
struct NamedFacts<'a> {
    types: Vec<&'a TypeHint>,
    target: Option<&'a (String, String)>,
    imports: Vec<(&'a str, Vec<&'a str>, bool, Option<&'a String>)>,
}

fn grouped<'a, T, K: Ord>(items: &'a [T], key: impl Fn(&'a T) -> K) -> BTreeMap<K, Vec<&'a T>> {
    let mut groups = BTreeMap::<K, Vec<&T>>::new();
    for item in items {
        groups.entry(key(item)).or_default().push(item);
    }
    groups
}

fn changed_groups<K: Ord, V: PartialEq>(
    old: &BTreeMap<K, V>,
    new: &BTreeMap<K, V>,
    mut emit: impl FnMut(&K),
) {
    for key in old.keys().chain(new.keys()) {
        if old.get(key) != new.get(key) {
            emit(key);
        }
    }
}

impl FileFacts {
    pub fn new(parse: &ParseBlob) -> Self {
        Self {
            language: parse.language.clone(),
            go_package: parse.dispatch.go_package.clone(),
            types: parse.dispatch.types.clone(),
            methods: parse.dispatch.methods.clone(),
            fields: parse.dispatch.fields.clone(),
            returns: parse.dispatch.returns.clone(),
            static_facts: parse.dispatch.static_facts.clone(),
            imports: if parse.language == "python" {
                join::dispatch::python_reexports(parse)
                    .into_iter()
                    .map(|(module_path, names)| ImportFact {
                        module_path,
                        names,
                        default_import: None,
                    })
                    .collect()
            } else {
                parse
                    .imports
                    .iter()
                    .map(|import| ImportFact {
                        module_path: import.module_path.clone(),
                        names: import.names.clone(),
                        default_import: import.default_import.clone(),
                    })
                    .collect()
            },
            default_export_symbol: parse.default_export_symbol.clone(),
            import_targets: BTreeMap::new(),
            type_targets: BTreeMap::new(),
        }
    }

    /// A parse blob carrying only what [`Resolver`] reads. Fields the resolver
    /// never reads (symbols, references, AST nodes, import positions, sites)
    /// are left empty.
    pub fn resolver_parse(&self) -> ParseBlob {
        ParseBlob {
            entry_point_symbols: Vec::new(),
            dispatch: DispatchFacts {
                go_package: self.go_package.clone(),
                types: self.types.clone(),
                methods: self.methods.clone(),
                sites: Vec::new(),
                fields: self.fields.clone(),
                returns: self.returns.clone(),
                static_facts: self.static_facts.clone(),
            },
            extractor_version: String::new(),
            language: self.language.clone(),
            ast_nodes: Vec::new(),
            symbols: Vec::new(),
            default_export_symbol: self.default_export_symbol.clone(),
            exported_symbols: Vec::new(),
            callable_symbols: Vec::new(),
            python_bindings: Vec::new(),
            rust_scopes: None,
            imports: self
                .imports
                .iter()
                .map(|import| BlobImport {
                    ordinal: 0,
                    module_path: import.module_path.clone(),
                    names: import.names.clone(),
                    default_import: import.default_import.clone(),
                    namespace_import: None,
                    byte_start: 0,
                    byte_end: 0,
                    raw_text: String::new(),
                    type_only: false,
                    side_effect: false,
                })
                .collect(),
            refs: Vec::new(),
        }
    }

    /// The keys of every resolution that may read this file's facts, when the
    /// facts change from `old` to `new` (either side may be absent).
    pub fn changed_keys(
        path: &str,
        old: Option<&Self>,
        new: Option<&Self>,
        keys: &mut BTreeSet<String>,
    ) {
        if old == new {
            return;
        }
        keys.insert(dependency::file(path));
        keys.insert(dependency::directory(path));
        for facts in old.into_iter().chain(new) {
            StaticFacts::changed_keys(
                path,
                &facts.language,
                None,
                facts.static_facts.as_deref(),
                keys,
            );
            // A resolution that found this file through a method name recorded
            // only that name, so every method name of the file is affected.
            keys.extend(
                facts
                    .methods
                    .iter()
                    .map(|method| dependency::method(&facts.language, &method.name)),
            );
            if facts.language == "go" {
                keys.insert(dependency::GO_INTERFACES.to_string());
            }
        }
    }

    /// Diff name-addressed reads when the file keeps its identity and language.
    /// Go interface checks read whole method sets, so Go retains the coarse diff.
    pub fn changed_keys_by_method(
        path: &str,
        old: Option<&Self>,
        new: Option<&Self>,
        keys: &mut BTreeSet<String>,
    ) {
        if old == new {
            return;
        }
        let (Some(old), Some(new)) = (old, new) else {
            return Self::changed_keys(path, old, new, keys);
        };
        if old.language == "go" || old.language != new.language || old.go_package != new.go_package
        {
            return Self::changed_keys(path, Some(old), Some(new), keys);
        }
        let mut named = Vec::new();
        StaticFacts::changed_keys(
            path,
            &new.language,
            old.static_facts.as_deref(),
            new.static_facts.as_deref(),
            keys,
        );
        changed_groups(
            &grouped(&old.methods, |m| m.name.as_str()),
            &grouped(&new.methods, |m| m.name.as_str()),
            |name| named.push(dependency::method(&new.language, name)),
        );
        let (old_named, new_named) = (old.named_facts(), new.named_facts());
        changed_groups(&old_named, &new_named, |name| {
            named.push(dependency::type_name(path, name));
        });
        if old.default_export_symbol != new.default_export_symbol {
            named.push(dependency::type_name(path, "@default"));
        }
        changed_groups(
            &grouped(&old.types, |t| t.name.as_str()),
            &grouped(&new.types, |t| t.name.as_str()),
            |name| named.push(dependency::directory_type(path, name)),
        );
        changed_groups(
            &grouped(&old.fields, |f| (f.owner.as_str(), f.name.as_str())),
            &grouped(&new.fields, |f| (f.owner.as_str(), f.name.as_str())),
            |(owner, name)| named.push(dependency::field(path, owner, name)),
        );
        changed_groups(
            &grouped(&old.returns, |r| r.symbol.as_str()),
            &grouped(&new.returns, |r| r.symbol.as_str()),
            |symbol| named.push(dependency::return_hint(path, symbol)),
        );
        // The facts differ, so something a resolution may read changed. If no
        // name above accounts for it (for example the target of an import that
        // binds no local name), fall back to the whole-file keys rather than
        // invalidate nothing.
        if named.is_empty()
            && (old.static_facts == new.static_facts
                || old.imports != new.imports
                || old.import_targets != new.import_targets)
        {
            // Every Rust `use` leaf is such an import, so adding a line to a
            // widely read file would otherwise reach the callers of every
            // method name the file declares.
            if new.language == "rust" && old.same_but_for_nameless_imports(new) {
                return;
            }
            return Self::changed_keys(path, Some(old), Some(new), keys);
        }
        keys.extend(named);
    }

    /// Whether the only difference is in imports that bind no local name, and
    /// in their target files. No resolution can read either: an import is
    /// looked up by a name it binds (`view::File::imports_naming`), and a
    /// target only for an import found that way.
    ///
    /// A Rust `use` leaf (a path, an alias, `as _`, a glob, a macro or a
    /// trait) is recorded as its path alone, with no name. What it brings
    /// into scope is resolved separately, into `type_targets` and the
    /// file's own bindings, and a change there is a difference here.
    fn same_but_for_nameless_imports(&self, other: &Self) -> bool {
        type NamedImports<'a> = Vec<(&'a ImportFact, Option<&'a String>)>;
        /// The imports that bind a name, each with its target, and the
        /// targets of modules no import names.
        fn readable(facts: &FileFacts) -> (NamedImports<'_>, BTreeMap<&str, &str>) {
            let named = facts
                .imports
                .iter()
                .filter(|import| !import.names.is_empty() || import.default_import.is_some())
                .map(|import| (import, facts.import_targets.get(&import.module_path)))
                .collect();
            let modules = facts
                .imports
                .iter()
                .map(|import| import.module_path.as_str())
                .collect::<BTreeSet<_>>();
            let unattributed = facts
                .import_targets
                .iter()
                .filter(|(module, _)| !modules.contains(module.as_str()))
                .map(|(module, target)| (module.as_str(), target.as_str()))
                .collect();
            (named, unattributed)
        }
        // Listed field by field so that a new fact has to be considered here.
        let Self {
            language,
            go_package,
            types,
            methods,
            fields,
            returns,
            static_facts,
            imports: _,
            default_export_symbol,
            import_targets: _,
            type_targets,
        } = self;
        *language == other.language
            && *go_package == other.go_package
            && *types == other.types
            && *methods == other.methods
            && *fields == other.fields
            && *returns == other.returns
            && *static_facts == other.static_facts
            && *default_export_symbol == other.default_export_symbol
            && *type_targets == other.type_targets
            && readable(self) == readable(other)
    }

    fn named_facts(&self) -> BTreeMap<&str, NamedFacts<'_>> {
        let mut names = BTreeMap::<&str, NamedFacts<'_>>::new();
        for ty in &self.types {
            names.entry(&ty.name).or_default().types.push(ty);
        }
        for (name, target) in &self.type_targets {
            names.entry(name).or_default().target = Some(target);
        }
        for import in &self.imports {
            let mut locals = BTreeMap::<&str, Vec<&str>>::new();
            for specifier in &import.names {
                locals
                    .entry(crate::imports::specifier_local_name(specifier))
                    .or_default()
                    .push(specifier);
            }
            if let Some(default) = &import.default_import {
                locals.entry(default).or_default();
            }
            for (name, specifiers) in locals {
                names.entry(name).or_default().imports.push((
                    &import.module_path,
                    specifiers,
                    import.default_import.as_deref() == Some(name),
                    self.import_targets.get(&import.module_path),
                ));
            }
        }
        names
    }
}
aft_store::heap_bytes_of_fields!(ImportFact {
    module_path,
    names,
    default_import,
});
aft_store::heap_bytes_of_fields!(FileFacts {
    language,
    go_package,
    types,
    methods,
    fields,
    returns,
    static_facts,
    imports,
    default_export_symbol,
    import_targets,
    type_targets,
});
