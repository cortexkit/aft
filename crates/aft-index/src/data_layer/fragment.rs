//! A fragment: one file's call-graph resolution in one checkout, as stored.
//!
//! A fragment is keyed by the file's content record and its path. It holds
//! what each reference resolved to, the method-call sites kept with their
//! resolutions, the dispatch type targets, and everything the resolution
//! recorded about its inputs, so another checkout can reuse it after
//! replaying those inputs. The caller's path and record key are the
//! fragment's key and are not repeated inside it.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use aft_store::content::codec::{Decoder, Encoder};
use aft_store::content::DecodeError;

use super::callgraph::{FileResolution, SiteResolution};
use crate::callgraph_store::join::dispatch::declared::{
    DeclaredMethods, MethodRow, OwnerRow, TraitRow,
};
use crate::callgraph_store::join::dispatch::{Protected, Resolution, SiteHint, Target};
use crate::callgraph_store::join::record::{
    decode_binding, decode_dispatch, encode_binding, encode_dispatch,
};
use crate::callgraph_store::join::{BlobRefKind, DerivedRow, ResolutionStatus};

#[path = "fragment_strings.rs"]
mod strings;

const FORMAT: u8 = 4;
/// The fragment format, for a build that names what its saved work
/// depends on.
pub(crate) const FORMAT_VERSION: u8 = FORMAT;

const KINDS: [BlobRefKind; 9] = [
    BlobRefKind::Construction,
    BlobRefKind::CallbackRef,
    BlobRefKind::Call,
    BlobRefKind::ValueRef,
    BlobRefKind::Import,
    BlobRefKind::Module,
    BlobRefKind::Reexport,
    BlobRefKind::ExportAlias,
    BlobRefKind::MacroMention,
];

const PROVENANCES: [&str; 4] = ["exact", "dispatch", "name_match", "type_match"];

fn kind_code(kind: BlobRefKind) -> u8 {
    KINDS
        .iter()
        .position(|known| *known == kind)
        .and_then(|code| u8::try_from(code).ok())
        .expect("every reference kind is listed")
}

/// Encodes `file`.
///
/// # Panics
///
/// When a method-call target has a provenance not listed in
/// [`PROVENANCES`], which a resolver change must add.
#[must_use]
pub(crate) fn encode(file: &FileResolution) -> Vec<u8> {
    encode_checked(file, None).expect("an unguarded fragment cannot stop")
}

pub(super) fn encode_checked(
    file: &FileResolution,
    guard: Option<&super::refresh_memory::RefreshMemory>,
) -> Result<Vec<u8>, super::refresh_memory::RefreshStop> {
    encode_with_sites(file, &file.sites, &file.site_dependencies, guard)
}

/// Encodes new method-call site results without copying the unchanged rows,
/// binding, or dispatch data from the earlier resolution.
pub(super) fn encode_with_sites(
    file: &FileResolution,
    sites: &[SiteResolution],
    dependencies: &BTreeSet<String>,
    guard: Option<&super::refresh_memory::RefreshMemory>,
) -> Result<Vec<u8>, super::refresh_memory::RefreshStop> {
    Ok(strings::encode(&encode_expanded(
        file,
        sites,
        dependencies,
        guard,
    )?))
}

/// The string table in the format used by older builds, without a magic header.
#[cfg(test)]
pub(crate) fn encode_legacy(file: &FileResolution) -> Vec<u8> {
    encode_expanded(file, &file.sites, &file.site_dependencies, None)
        .expect("an unguarded fragment cannot stop")
}

fn encode_expanded(
    file: &FileResolution,
    sites: &[SiteResolution],
    dependencies: &BTreeSet<String>,
    guard: Option<&super::refresh_memory::RefreshMemory>,
) -> Result<Vec<u8>, super::refresh_memory::RefreshStop> {
    use super::refresh_memory::RefreshChecks;

    let mut out = Encoder::default();
    out.byte(FORMAT);
    // First, so that reading them alone decodes nothing else.
    encode_declared(&mut out, &file.methods);
    out.usize(file.rows.len());
    for row in &file.rows {
        out.u32(row.ref_ordinal);
        out.byte(kind_code(row.kind));
        out.bool(row.status == ResolutionStatus::Resolved);
        out.opt_str(
            row.target_path
                .as_deref()
                .map(|path| std::str::from_utf8(path).expect("checkout paths are UTF-8")),
        );
        out.opt_str(row.target_symbol.as_deref());
    }
    encode_binding(&mut out, &file.binding);
    match &file.dispatch {
        None => out.bool(false),
        Some(dispatch) => {
            out.bool(true);
            encode_dispatch(&mut out, dispatch);
        }
    }
    let mut answers = Vec::new();
    let mut by_value = HashMap::<&Resolution, usize>::new();
    let mut by_pointer = HashMap::new();
    let mut site_answers = Vec::with_capacity(sites.len());
    for kept in sites {
        guard.site()?;
        // A memoized answer can be wide; hash its contents only the first
        // time we see its pointer, but also merge equal non-memoized answers.
        let index = by_pointer
            .entry(Arc::as_ptr(&kept.resolution))
            .or_insert_with(|| {
                *by_value.entry(&kept.resolution).or_insert_with(|| {
                    let index = answers.len();
                    answers.push(&*kept.resolution);
                    index
                })
            });
        site_answers.push(*index);
    }
    out.usize(answers.len());
    for resolution in answers {
        out.usize(resolution.targets.len());
        for target in &resolution.targets {
            out.str(&target.file);
            out.str(&target.symbol);
            out.byte(
                PROVENANCES
                    .iter()
                    .position(|known| *known == target.provenance)
                    .and_then(|code| u8::try_from(code).ok())
                    .expect("every target provenance is listed"),
            );
        }
        match &resolution.protected {
            Protected::None => out.byte(0),
            Protected::Inline(methods) => {
                out.byte(1);
                out.usize(methods.len());
                for (file, symbol) in methods {
                    out.str(file);
                    out.str(symbol);
                }
            }
            Protected::AllNamed { language, name } => {
                out.byte(2);
                out.str(language);
                out.str(name);
            }
        }
        out.usize(resolution.unresolved);
        out.usize(resolution.external);
        out.usize(resolution.dynamic);
    }
    out.usize(sites.len());
    for (kept, index) in sites.iter().zip(site_answers) {
        let site = &kept.site;
        out.u32(site.ordinal);
        out.opt_str(site.caller.as_deref());
        out.u32(site.line);
        out.opt_str(site.member.as_deref());
        out.opt_str(site.receiver.as_deref());
        out.bool(site.dynamic);
        out.usize(index);
    }
    out.usize(dependencies.len());
    for key in dependencies {
        out.str(key);
    }
    Ok(out.finish())
}

/// Decodes a fragment of the file at `path` whose content record has the
/// key `record_key`.
///
/// # Errors
///
/// When the bytes are not a fragment this build wrote.
pub(crate) fn decode(
    record_key: &str,
    path: &str,
    bytes: &[u8],
) -> Result<FileResolution, DecodeError> {
    let expanded = strings::decode(bytes)?;
    decode_expanded(record_key, path, &expanded)
}

fn decode_expanded(
    record_key: &str,
    path: &str,
    bytes: &[u8],
) -> Result<FileResolution, DecodeError> {
    let mut input = Decoder::new(bytes)?;
    if input.byte()? != FORMAT {
        return Err(DecodeError("unknown fragment format"));
    }
    let methods = decode_declared(&mut input)?;
    // Each row takes at least five bytes (ordinal, kind, status and two
    // optional strings), so a count the bytes cannot hold fails before
    // anything is reserved.
    let count = input.count_of(5)?;
    let mut rows = Vec::with_capacity(count);
    for _ in 0..count {
        let ref_ordinal = input.u32()?;
        let kind = *KINDS
            .get(usize::from(input.byte()?))
            .ok_or(DecodeError("unknown reference kind"))?;
        let status = if input.bool()? {
            ResolutionStatus::Resolved
        } else {
            ResolutionStatus::Unresolved
        };
        rows.push(DerivedRow {
            caller_blob_key: record_key.to_string(),
            ref_ordinal,
            caller_path: path.as_bytes().to_vec(),
            kind,
            status,
            target_path: input.opt_string()?.map(String::into_bytes),
            target_symbol: input.opt_string()?,
        });
    }
    let binding = decode_binding(&mut input)?;
    let dispatch = if input.bool()? {
        Some(decode_dispatch(&mut input)?)
    } else {
        None
    };
    // Two set counts and three counters, even for an empty answer.
    let count = input.count_of(5)?;
    let mut answers = Vec::with_capacity(count);
    for _ in 0..count {
        let targets = (0..input.count_of(3)?)
            .map(|_| {
                Ok(Target {
                    file: input.string()?,
                    symbol: input.string()?,
                    provenance: PROVENANCES
                        .get(usize::from(input.byte()?))
                        .copied()
                        .ok_or(DecodeError("unknown target provenance"))?,
                })
            })
            .collect::<Result<_, DecodeError>>()?;
        let protected = match input.byte()? {
            0 => Protected::None,
            1 => Protected::Inline(
                (0..input.count_of(2)?)
                    .map(|_| Ok((input.string()?, input.string()?)))
                    .collect::<Result<_, DecodeError>>()?,
            ),
            2 => Protected::AllNamed {
                language: input.string()?,
                name: input.string()?,
            },
            _ => return Err(DecodeError("unknown form of protected methods")),
        };
        answers.push(Arc::new(Resolution {
            targets,
            protected,
            unresolved: input.usize()?,
            external: input.usize()?,
            dynamic: input.usize()?,
        }));
    }
    // Ordinal, caller, line, member, receiver, dynamic flag and answer index.
    let count = input.count_of(7)?;
    let mut sites = Vec::with_capacity(count);
    for _ in 0..count {
        let site = SiteHint {
            ordinal: input.u32()?,
            caller: input.opt_string()?,
            line: input.u32()?,
            member: input.opt_string()?,
            receiver: input.opt_string()?,
            dynamic: input.bool()?,
        };
        let answer = answers
            .get(input.usize()?)
            .ok_or(DecodeError("unknown resolution answer index"))?;
        sites.push(SiteResolution {
            site,
            resolution: Arc::clone(answer),
        });
    }
    let site_dependencies = (0..input.count()?)
        .map(|_| input.string())
        .collect::<Result<BTreeSet<_>, _>>()?;
    input.finish()?;
    Ok(FileResolution {
        rows,
        binding,
        dispatch,
        sites,
        site_dependencies,
        methods,
    })
}

fn encode_declared(out: &mut Encoder, declared: &DeclaredMethods) {
    fn found(out: &mut Encoder, found: Option<(&String, &String)>) {
        out.bool(found.is_some());
        if let Some((file, name)) = found {
            out.str(file);
            out.str(name);
        }
    }
    let DeclaredMethods {
        language,
        rows,
        owners,
        traits,
        dependencies,
    } = declared;
    out.str(language);
    out.usize(owners.len());
    for owner in owners {
        out.str(&owner.name);
        for at in [&owner.found, &owner.scoped] {
            found(out, at.as_ref().map(|(file, name)| (file, name)));
        }
        out.usize(owner.above.len());
        for (file, name) in &owner.above {
            out.str(file);
            out.str(name);
        }
    }
    out.usize(traits.len());
    for each in traits {
        out.str(&each.name);
        for at in [&each.found, &each.scoped] {
            found(out, at.as_ref().map(|(file, name, _)| (file, name)));
            out.bool(at.as_ref().is_some_and(|(_, _, interface)| *interface));
        }
    }
    out.usize(rows.len());
    for row in rows {
        out.str(&row.name);
        out.str(&row.symbol);
        out.str(&row.shape);
        out.bool(row.has_body);
        out.usize(row.owner);
        out.usize(row.trait_name.map_or(0, |at| at + 1));
        out.bool(row.is_abstract);
    }
    out.usize(dependencies.len());
    for key in dependencies {
        out.str(key);
    }
}

fn decode_declared(input: &mut Decoder<'_>) -> Result<DeclaredMethods, DecodeError> {
    fn found(input: &mut Decoder<'_>) -> Result<Option<(String, String)>, DecodeError> {
        input
            .bool()?
            .then(|| Ok((input.string()?, input.string()?)))
            .transpose()
    }
    fn found_trait(input: &mut Decoder<'_>) -> Result<Option<(String, String, bool)>, DecodeError> {
        let (at, interface) = (found(input)?, input.bool()?);
        Ok(at.map(|(file, name)| (file, name, interface)))
    }
    let language = input.string()?;
    let owners = (0..input.count_of(4)?)
        .map(|_| {
            Ok(OwnerRow {
                name: input.string()?,
                found: found(input)?,
                scoped: found(input)?,
                above: (0..input.count_of(2)?)
                    .map(|_| Ok((input.string()?, input.string()?)))
                    .collect::<Result<_, DecodeError>>()?,
            })
        })
        .collect::<Result<Vec<_>, DecodeError>>()?;
    let traits = (0..input.count_of(5)?)
        .map(|_| {
            Ok(TraitRow {
                name: input.string()?,
                found: found_trait(input)?,
                scoped: found_trait(input)?,
            })
        })
        .collect::<Result<Vec<_>, DecodeError>>()?;
    let rows = (0..input.count_of(7)?)
        .map(|_| {
            let row = MethodRow {
                name: input.string()?,
                symbol: input.string()?,
                shape: input.string()?,
                has_body: input.bool()?,
                owner: input.usize()?,
                trait_name: input.usize()?.checked_sub(1),
                is_abstract: input.bool()?,
            };
            if row.owner >= owners.len() || row.trait_name.is_some_and(|at| at >= traits.len()) {
                return Err(DecodeError("a method row names an unknown owner or trait"));
            }
            Ok(row)
        })
        .collect::<Result<Vec<_>, DecodeError>>()?;
    let dependencies = (0..input.count()?)
        .map(|_| input.string())
        .collect::<Result<_, DecodeError>>()?;
    Ok(DeclaredMethods {
        language,
        rows,
        owners,
        traits,
        dependencies,
    })
}

/// `declared` alone, as [`decode_declared_methods`] reads it.
pub(crate) fn encode_declared_methods(declared: &DeclaredMethods) -> Vec<u8> {
    let mut out = Encoder::default();
    out.byte(FORMAT);
    encode_declared(&mut out, declared);
    strings::encode(&out.finish())
}

/// The method rows of a fragment, or of [`encode_declared_methods`],
/// decoding nothing after them.
///
/// # Errors
///
/// When the bytes are not a fragment this build wrote.
pub(crate) fn decode_declared_methods(bytes: &[u8]) -> Result<DeclaredMethods, DecodeError> {
    let expanded = strings::decode(bytes)?;
    let mut input = Decoder::new(&expanded)?;
    if input.byte()? != FORMAT {
        return Err(DecodeError("unknown fragment format"));
    }
    decode_declared(&mut input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_interns_equal_answers_by_value() {
        let answer = Resolution {
            targets: [Target {
                file: "target.rs".into(),
                symbol: "run".into(),
                provenance: "name_match",
            }]
            .into(),
            protected: Protected::Inline([("target.rs".into(), "run".into())].into()),
            unresolved: 1,
            external: 2,
            dynamic: 3,
        };
        let other = Resolution {
            dynamic: 4,
            ..answer.clone()
        };
        let resolution = FileResolution {
            sites: [answer.clone(), answer, other]
                .into_iter()
                .enumerate()
                .map(|(i, answer)| SiteResolution {
                    site: SiteHint {
                        ordinal: i as u32,
                        line: i as u32 + 1,
                        caller: None,
                        member: None,
                        receiver: None,
                        dynamic: false,
                    },
                    resolution: Arc::new(answer),
                })
                .collect(),
            ..Default::default()
        };
        assert!(!Arc::ptr_eq(
            &resolution.sites[0].resolution,
            &resolution.sites[1].resolution
        ));
        let bytes = encode(&resolution);
        let decoded = decode("record", "caller.rs", &bytes).unwrap();
        assert_eq!(decoded, resolution);
        assert!(Arc::ptr_eq(
            &decoded.sites[0].resolution,
            &decoded.sites[1].resolution
        ));
        assert!(!Arc::ptr_eq(
            &decoded.sites[0].resolution,
            &decoded.sites[2].resolution
        ));
    }

    #[test]
    fn fragment_front_coding_roundtrip_and_every_truncation_is_rejected() {
        let resolution = FileResolution {
            site_dependencies: [
                "r:src/long/path/é.rs",
                "t:src/long/path/é.rs\tÉclair",
                "t:src/long/path/é.rs\tÉtape",
                "ret:src/long/path/é.rs\tmake",
                "f:src/long/path/é.rs\tÉclair\tname",
                "d:src/long/path\tMissing",
                "m:rust\trun",
                "g:",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            ..FileResolution::default()
        };
        let bytes = encode(&resolution);
        assert_eq!(decode("record", "caller.rs", &bytes).unwrap(), resolution);
        for end in 0..bytes.len() {
            assert!(
                decode("record", "caller.rs", &bytes[..end]).is_err(),
                "accepted truncation at {end}"
            );
        }
        let mut trailing = bytes;
        trailing.push(0);
        assert!(decode("record", "caller.rs", &trailing).is_err());
    }
}

#[cfg(test)]
mod decode_probe {
    use super::*;
    use aft_store::cache::BlockCache;
    use aft_store::graph::GraphSegment;
    use aft_store::ids::{Digest128, FamilyId};
    use aft_store::segment::{Segment, BLOCK_LEN};
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    #[ignore = "requires a persisted AFT_FRAGMENT_PROBE segment"]
    fn fragment_front_coding_corpus_decode_cost() {
        let path = std::env::var("AFT_FRAGMENT_PROBE").expect("segment path required");
        let header = std::fs::read(&path).unwrap();
        let family =
            FamilyId::from_digest(Digest128::from_bytes(header[16..32].try_into().unwrap()));
        let segment = Segment::open(
            std::path::Path::new(&path),
            family,
            &super::super::graph_store::known_sections()
                .into_iter()
                .chain(aft_store::text::KNOWN)
                .collect::<Vec<_>>(),
            Arc::new(BlockCache::new(16 * BLOCK_LEN)),
        )
        .unwrap();
        let graph = GraphSegment::open(&segment).unwrap().unwrap();
        let records = (0..graph.len())
            .map(|ordinal| {
                let coded = graph.fragment(ordinal).unwrap();
                let expanded = strings::decode(&coded).unwrap();
                let original = decode_expanded("probe", "probe", &expanded).unwrap();
                let compacted = decode("probe", "probe", &coded).unwrap();
                assert_eq!(compacted, original);
                (coded, expanded)
            })
            .collect::<Vec<_>>();
        assert!(!records.is_empty());
        let mut timings = Vec::new();
        for _ in 0..3 {
            let started = Instant::now();
            for (_, expanded) in &records {
                std::hint::black_box(decode_expanded("probe", "probe", expanded).unwrap());
            }
            let original_ms = started.elapsed().as_secs_f64() * 1000.0;
            let started = Instant::now();
            for (coded, _) in &records {
                std::hint::black_box(decode("probe", "probe", coded).unwrap());
            }
            timings.push(serde_json::json!({"original_ms": original_ms, "front_coded_ms": started.elapsed().as_secs_f64() * 1000.0}));
        }
        println!(
            "FRAGMENT_DECODE_COST {}",
            serde_json::json!({"records": records.len(), "runs": timings})
        );
    }
}
