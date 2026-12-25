//! The rows of the methods one file declares, as its fragment stores them,
//! and which calls a change of them reaches.
//!
//! See [`super::rows`] for what a row is. A row says nothing about where its
//! method is in the file, so moving methods changes no row.

use std::collections::{BTreeMap, BTreeSet};

use super::{dependency, Resolver};

/// A type: its file and name.
type At = (String, String);

/// Everything the method-call rules read about the methods of one file.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeclaredMethods {
    pub language: String,
    /// In the order of the file's facts: where several share a symbol, the
    /// rules read the first.
    pub rows: Vec<MethodRow>,
    /// The owners the rows name, each once.
    pub owners: Vec<OwnerRow>,
    /// The traits the rows name, each once.
    pub traits: Vec<TraitRow>,
    /// The keys every lookup behind the rows recorded.
    pub dependencies: BTreeSet<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MethodRow {
    pub name: String,
    pub symbol: String,
    pub shape: String,
    pub has_body: bool,
    /// The position of the method's owner in [`DeclaredMethods::owners`].
    pub owner: usize,
    /// The position of its trait in [`DeclaredMethods::traits`].
    pub trait_name: Option<usize>,
    /// Whether an unknown receiver may reach the method through an interface
    /// or a trait. Set for the first method of a symbol only.
    pub is_abstract: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OwnerRow {
    /// As the file spells it.
    pub name: String,
    pub found: Option<At>,
    /// What the file's Rust scope binds the name to, when it binds it.
    pub scoped: Option<At>,
    /// The types above the one the file itself declares under the name.
    pub above: BTreeSet<At>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TraitRow {
    /// As the file spells it.
    pub name: String,
    /// The type found and whether it is an interface.
    pub found: Option<(String, String, bool)>,
    /// As [`OwnerRow::scoped`], with whether it is a trait.
    pub scoped: Option<(String, String, bool)>,
}

/// The rows of one method name in one file, with what they point to.
type Named<'r> = Vec<(&'r MethodRow, &'r OwnerRow, Option<&'r TraitRow>)>;

/// The calls a change of method rows reaches, by the keys they record.
#[derive(Default)]
pub struct ChangedRows {
    pub keys: BTreeSet<String>,
    /// For each language and name, the files that began (`true`) or ceased
    /// to declare a method of it. Whether any file declares one is part of
    /// an unknown receiver's answer.
    pub declaring: BTreeMap<(String, String), BTreeMap<String, bool>>,
}

impl DeclaredMethods {
    /// Its rows by method name.
    fn by_name(&self) -> BTreeMap<&str, Named<'_>> {
        let mut names = BTreeMap::<&str, Named<'_>>::new();
        for row in &self.rows {
            names.entry(&row.name).or_default().push((
                row,
                &self.owners[row.owner],
                row.trait_name.map(|at| &self.traits[at]),
            ));
        }
        names
    }
}

impl ChangedRows {
    /// Adds the difference between the rows `file` had and has; `None` for a
    /// file that does not exist on that side.
    pub fn add(
        &mut self,
        file: &str,
        old: Option<&DeclaredMethods>,
        new: Option<&DeclaredMethods>,
    ) {
        let no_names = BTreeMap::new;
        match (old, new) {
            (Some(old), Some(new)) if old.language == new.language => {
                self.names(file, &old.language, &old.by_name(), &new.by_name());
            }
            _ => {
                if let Some(old) = old {
                    self.names(file, &old.language, &old.by_name(), &no_names());
                }
                if let Some(new) = new {
                    self.names(file, &new.language, &no_names(), &new.by_name());
                }
            }
        }
    }

    fn names(
        &mut self,
        file: &str,
        language: &str,
        old: &BTreeMap<&str, Named<'_>>,
        new: &BTreeMap<&str, Named<'_>>,
    ) {
        let names = old.keys().chain(new.keys()).copied();
        for name in names.collect::<BTreeSet<_>>() {
            let (old, new) = (old.get(name), new.get(name));
            if same_rows(old, new) {
                continue;
            }
            if old.is_some() != new.is_some() {
                self.declaring
                    .entry((language.to_string(), name.to_string()))
                    .or_default()
                    .insert(file.to_string(), new.is_some());
            }
            let abstract_symbols = |rows: Option<&Named<'_>>| {
                let rows = rows.into_iter().flatten();
                rows.filter(|(row, ..)| row.is_abstract)
                    .map(|(row, ..)| row.symbol.clone())
                    .collect::<BTreeSet<_>>()
            };
            if abstract_symbols(old) != abstract_symbols(new) {
                self.keys.insert(dependency::unknown(language, name));
            }
        }
    }
}

/// Whether two files' rows of one name are the same, whatever their tables'
/// positions.
fn same_rows(old: Option<&Named<'_>>, new: Option<&Named<'_>>) -> bool {
    let facts = |row: &MethodRow| {
        (
            row.symbol.clone(),
            row.shape.clone(),
            row.has_body,
            row.is_abstract,
        )
    };
    match (old, new) {
        (Some(old), Some(new)) => {
            old.len() == new.len()
                && old.iter().zip(new).all(|(old, new)| {
                    facts(old.0) == facts(new.0) && old.1 == new.1 && old.2 == new.2
                })
        }
        (None, None) => true,
        _ => false,
    }
}

impl Resolver<'_> {
    /// The rows of the methods `path` declares, or `None` when it has no
    /// facts. Leaves the keys recorded so far as they were.
    pub fn declared_methods(&self, path: &str) -> Option<DeclaredMethods> {
        let parse = self.lookup(path)?;
        let (declared, dependencies) = self.recording(|| {
            let mut declared = DeclaredMethods {
                language: parse.language.clone(),
                ..DeclaredMethods::default()
            };
            let mut owners = BTreeMap::<&str, usize>::new();
            let mut traits = BTreeMap::<&str, usize>::new();
            let mut symbols = BTreeSet::new();
            let scoped = |name: &str| {
                let scoped = (parse.language == "rust").then(|| self.row_scope(path, name))?;
                scoped.scoped.then(|| scoped.found.clone())?
            };
            for (group, method) in super::view::methods(parse) {
                let owner = *owners.entry(&method.owner).or_insert_with(|| {
                    declared.owners.push(OwnerRow {
                        name: method.owner.clone(),
                        found: self.row_type(path, &method.owner).at(),
                        scoped: scoped(&method.owner).map(|(file, name, _)| (file, name)),
                        above: self.row_above(path, group, &method.owner),
                    });
                    declared.owners.len() - 1
                });
                let trait_name = method.trait_name.as_deref().map(|name| {
                    *traits.entry(name).or_insert_with(|| {
                        let found = self.row_type(path, name);
                        declared.traits.push(TraitRow {
                            name: name.to_string(),
                            found: found
                                .at()
                                .map(|(file, name)| (file, name, found.is_interface())),
                            scoped: scoped(name),
                        });
                        declared.traits.len() - 1
                    })
                });
                let is_abstract = symbols.insert((&method.name, &method.symbol))
                    && !["go", "python"].contains(&parse.language.as_str())
                    && self.is_abstract(path, &parse.language, &method.name, method);
                declared.rows.push(MethodRow {
                    name: method.name.clone(),
                    symbol: method.symbol.clone(),
                    shape: method.shape.clone(),
                    has_body: method.has_body,
                    owner,
                    trait_name,
                    is_abstract,
                });
            }
            declared
        });
        Some(DeclaredMethods {
            dependencies,
            ..declared
        })
    }
}

aft_store::heap_bytes_of_fields!(DeclaredMethods {
    language,
    rows,
    owners,
    traits,
    dependencies,
});
aft_store::heap_bytes_of_fields!(MethodRow {
    name,
    symbol,
    shape,
    has_body,
    owner,
    trait_name,
    is_abstract,
});
aft_store::heap_bytes_of_fields!(OwnerRow {
    name,
    found,
    scoped,
    above,
});
aft_store::heap_bytes_of_fields!(TraitRow {
    name,
    found,
    scoped,
});
