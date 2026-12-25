pub use aft_parse::callgraph_store::join::dispatch::projected::*;

// Shared import scope for the unit tests below.
#[cfg(test)]
#[allow(unused_imports)]
use super::declared::{DeclaredMethods, MethodRow, OwnerRow, TraitRow};
#[cfg(test)]
#[allow(unused_imports)]
use super::{dependency, DispatchFacts, MethodHint, ParseBlob, Resolver, SiteHint, TypeHint};
#[cfg(test)]
#[allow(unused_imports)]
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod scratch_tests {
    use super::*;

    fn hint(name: &str) -> MethodHint {
        MethodHint {
            owner: "Owner".to_string(),
            trait_name: Some(format!("Trait\u{0}{name}")),
            name: name.to_string(),
            symbol: format!("Owner::{name}"),
            has_body: true,
            shape: "(&self)".to_string(),
            private: false,
        }
    }

    fn sample_declared() -> DeclaredMethods {
        let at = |name: &str| ("src/é.rs".to_string(), name.to_string());
        let row = |trait_name| MethodRow {
            name: "run".into(),
            symbol: "Owner::run".into(),
            shape: "(&self)".into(),
            has_body: true,
            owner: 0,
            trait_name,
            is_abstract: trait_name.is_none(),
        };
        DeclaredMethods {
            language: "rust".into(),
            rows: vec![row(None), row(Some(0))],
            owners: vec![OwnerRow {
                name: "Owner".into(),
                found: Some(at("Owner")),
                scoped: None,
                above: [at("Base"), at("Root")].into(),
            }],
            traits: vec![TraitRow {
                name: "Run".into(),
                found: None,
                scoped: Some(("src/api.rs".into(), "Run".into(), true)),
            }],
            dependencies: ["r:src/é.rs".into(), "d:src".into()].into(),
        }
    }

    /// A record with every part set, including empty and missing text, a
    /// zero byte and text that is not ASCII.
    fn record() -> FileRecord {
        let facts = declarations_of(
            "python".to_string(),
            Some("pkg".to_string()),
            vec![
                TypeHint {
                    name: "Owner".to_string(),
                    bases: vec!["Base".to_string(), String::new()],
                    interface: false,
                    closed: true,
                },
                TypeHint {
                    name: "Ünïcode".to_string(),
                    bases: Vec::new(),
                    interface: true,
                    closed: false,
                },
            ],
            vec![hint("run"), hint("")],
        );
        let projections = BTreeMap::from([
            (
                "Base".to_string(),
                ProjectedType {
                    found: Some(("pkg/base.py".to_string(), 3)),
                    scope: None,
                    dependencies: vec!["r:pkg/base.py".to_string(), "t:x\ty".to_string()].into(),
                },
            ),
            (
                "@field:x".to_string(),
                ProjectedType {
                    found: None,
                    scope: None,
                    dependencies: Default::default(),
                },
            ),
        ]);
        let mro = BTreeMap::from([
            (
                "Owner".to_string(),
                ProjectedMro {
                    mro: Some(vec![
                        ("pkg/a.py".to_string(), "Owner".to_string()),
                        ("pkg/base.py".to_string(), "Base".to_string()),
                    ]),
                    dependencies: vec!["m:run".to_string()].into_boxed_slice(),
                },
            ),
            (
                "Other".to_string(),
                ProjectedMro {
                    mro: None,
                    dependencies: Box::default(),
                },
            ),
        ]);
        let sites = vec![
            SiteRecord {
                site: SiteHint {
                    ordinal: 7,
                    caller: Some("Owner::run".to_string()),
                    line: 12,
                    member: Some("run".to_string()),
                    receiver: Some("@super:Owner".to_string()),
                    dynamic: false,
                },
                associated: true,
                keeps_ordinary_edge: false,
            },
            SiteRecord {
                site: SiteHint {
                    ordinal: u32::MAX,
                    caller: None,
                    line: 0,
                    member: None,
                    receiver: None,
                    dynamic: true,
                },
                associated: false,
                keeps_ordinary_edge: true,
            },
        ];
        FileRecord {
            facts,
            projections,
            mro,
            complete_names: true,
            resolvable_name_projections: 5,
            sites,
            associated: vec![7],
            declared: sample_declared(),
        }
    }

    #[test]
    fn a_scratch_encoded_record_decodes_equal() {
        let record = record();
        let mut bytes = Vec::new();
        record.encode_scratch(&mut bytes).unwrap();
        assert_eq!(FileRecord::decode_scratch(&bytes).unwrap(), record);

        // An empty record too.
        let empty = FileRecord {
            facts: declarations_of(String::new(), None, Vec::new(), Vec::new()),
            projections: BTreeMap::new(),
            mro: BTreeMap::new(),
            complete_names: false,
            resolvable_name_projections: 0,
            sites: Vec::new(),
            associated: Vec::new(),
            declared: Default::default(),
        };
        let mut empty_bytes = Vec::new();
        empty.encode_scratch(&mut empty_bytes).unwrap();
        assert_eq!(FileRecord::decode_scratch(&empty_bytes).unwrap(), empty);
    }

    #[test]
    fn bytes_that_are_not_one_scratch_record_fail_to_decode() {
        let mut bytes = Vec::new();
        record().encode_scratch(&mut bytes).unwrap();
        for len in 0..bytes.len() {
            assert!(
                FileRecord::decode_scratch(&bytes[..len]).is_err(),
                "a record cut to {len} of {} bytes decoded",
                bytes.len()
            );
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(FileRecord::decode_scratch(&longer).is_err());
        let mut other = bytes;
        other[0] = SCRATCH_FORMAT + 1;
        assert!(FileRecord::decode_scratch(&other).is_err());
    }
}
