//! What readers of a file's bound surface ask it, and a number that equal
//! surfaces have in common, for finding one that is held already.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

use super::{DbFileIndex, ReexportIndex};

impl DbFileIndex {
    /// The modules this file declares, each with the file it names.
    pub fn declared_module_targets(&self) -> &HashMap<String, Option<String>> {
        &self.declared_module_targets
    }

    /// Equal for equal surfaces, whatever order their maps list entries in.
    /// Different surfaces can have the same number (it leaves the Rust scopes
    /// out, for one), so whoever finds a surface by it must compare the two.
    pub fn fingerprint(&self) -> u64 {
        let Self {
            lang,
            exports,
            default_export,
            export_aliases,
            node_by_scoped,
            node_by_bare,
            node_kind_by_id,
            module_targets,
            declared_module_targets,
            macro_use_module_targets,
            reexports,
            rust_scopes,
        } = self;
        let mut hasher = DefaultHasher::new();
        lang.map(|lang| lang as usize).hash(&mut hasher);
        set(exports).hash(&mut hasher);
        default_export.hash(&mut hasher);
        for names in [
            export_aliases,
            node_by_scoped,
            node_by_bare,
            node_kind_by_id,
        ] {
            map(names).hash(&mut hasher);
        }
        for targets in [module_targets, declared_module_targets] {
            map(targets).hash(&mut hasher);
        }
        macro_use_module_targets.hash(&mut hasher);
        for ReexportIndex {
            target_file,
            named,
            wildcard,
        } in reexports
        {
            (target_file, map(named), wildcard).hash(&mut hasher);
        }
        rust_scopes.is_some().hash(&mut hasher);
        hasher.finish()
    }
}

fn one(entry: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    entry.hash(&mut hasher);
    hasher.finish()
}

/// The entries' own hashes added up, which no order changes.
fn sum(entries: impl ExactSizeIterator<Item = impl Hash>) -> (usize, u64) {
    let count = entries.len();
    (count, entries.map(one).fold(0, u64::wrapping_add))
}

fn map<V: Hash>(entries: &HashMap<String, V>) -> (usize, u64) {
    sum(entries.iter())
}

fn set(entries: &HashSet<String>) -> (usize, u64) {
    sum(entries.iter())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface(names: impl Iterator<Item = usize>) -> DbFileIndex {
        let mut surface = DbFileIndex::empty(None);
        for name in names {
            surface.exports.insert(format!("name{name}"));
            surface
                .node_by_bare
                .insert(format!("name{name}"), format!("id{name}"));
            surface.module_targets.insert(format!("m{name}"), None);
        }
        surface
    }

    #[test]
    fn equal_surfaces_have_one_fingerprint_whatever_their_order() {
        let (up, down) = (surface(0..200), surface((0..200).rev()));
        assert_eq!(up, down);
        assert_eq!(up.fingerprint(), down.fingerprint());
    }

    #[test]
    fn every_part_of_a_surface_counts() {
        let base = surface(0..3);
        let changes: [fn(&mut DbFileIndex); 8] = [
            |surface| surface.default_export = Some("x".into()),
            |surface| {
                surface.exports.remove("name1");
            },
            |surface| {
                surface.export_aliases.insert("a".into(), "b".into());
            },
            |surface| {
                surface.node_by_scoped.insert("a".into(), "b".into());
            },
            |surface| {
                surface.node_by_bare.insert("name1".into(), "id2".into());
            },
            |surface| {
                surface
                    .module_targets
                    .insert("m1".into(), Some("m1.rs".into()));
            },
            |surface| {
                surface.macro_use_module_targets.insert("m".into());
            },
            |surface| {
                surface.reexports.push(ReexportIndex {
                    target_file: None,
                    named: HashMap::new(),
                    wildcard: true,
                });
            },
        ];
        let mut seen = HashSet::from([base.fingerprint()]);
        for change in changes {
            let mut changed = base.clone();
            change(&mut changed);
            assert_ne!(changed, base);
            assert!(seen.insert(changed.fingerprint()), "{changed:?}");
        }
    }
}
