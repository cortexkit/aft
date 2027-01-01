//! Query-time code-reference facts, not syntax trees. Content records retain
//! definitions and call edges, but not every identifier accepted by this check
//! (imports and bare external type names count too).

use super::*;
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_ENTRIES: usize = 512;
const MAX_FILE_BYTES: usize = 128 * 1024;
// Includes the map slot, key, Arc, OnceLock, LRU stamp and allocator headers.
const ENTRY_BYTES: usize = 256;
type Key = (blake3::Hash, crate::parser::LangId, bool);
type Names = Vec<Box<str>>;
type CachedNames = OnceLock<Option<(Names, usize)>>;

struct Entry {
    // None means no name table can be cached: check only the names the caller
    // asked about against the same tree, without collecting the table again.
    names: Arc<CachedNames>,
    bytes: usize,
    used: u64,
}

#[derive(Default)]
struct State {
    entries: HashMap<Key, Entry>,
    bytes: usize,
    clock: u64,
}

struct Cache {
    state: Mutex<State>,
    max_bytes: usize,
    max_entries: usize,
}

impl Cache {
    fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            state: Mutex::new(State::default()),
            max_bytes,
            max_entries,
        }
    }

    fn evict(state: &mut State) {
        if let Some(key) = state
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.used)
            .map(|(key, _)| *key)
        {
            if let Some(entry) = state.entries.remove(&key) {
                state.bytes -= entry.bytes;
            }
        }
    }

    fn lookup_names(&self, key: Key, build: impl FnOnce() -> Option<Names>) -> Arc<CachedNames> {
        let cell = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.clock = state.clock.wrapping_add(1);
            let used = state.clock;
            if let Some(entry) = state.entries.get_mut(&key) {
                entry.used = used;
                waits::record_code_references(|counts| counts.hits += 1);
                Arc::clone(&entry.names)
            } else {
                waits::record_code_references(|counts| counts.misses += 1);
                while !state.entries.is_empty()
                    && (state.entries.len() >= self.max_entries
                        || state.bytes + ENTRY_BYTES > self.max_bytes)
                {
                    Self::evict(&mut state);
                }
                let cell = Arc::new(OnceLock::new());
                state.entries.insert(
                    key,
                    Entry {
                        names: Arc::clone(&cell),
                        bytes: ENTRY_BYTES,
                        used,
                    },
                );
                state.bytes += ENTRY_BYTES;
                cell
            }
        };
        let names = cell.get_or_init(|| {
            build().map(|names| {
                let bytes = names_bytes(&names);
                (names, bytes)
            })
        });
        let bytes = names.as_ref().map_or(0, |(_, bytes)| *bytes);
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(entry) = state
                .entries
                .get_mut(&key)
                .filter(|entry| Arc::ptr_eq(&entry.names, &cell))
            {
                if entry.bytes == ENTRY_BYTES {
                    entry.bytes += bytes;
                    state.bytes += bytes;
                }
            }
            while state.bytes > self.max_bytes {
                Self::evict(&mut state);
            }
        }
        cell
    }

    #[cfg(test)]
    fn lookup(
        &self,
        key: Key,
        identifier: &str,
        build: impl FnOnce() -> Option<Names>,
    ) -> Option<bool> {
        self.lookup_names(key, build)
            .get()?
            .as_ref()
            .map(|(names, _)| contains(names, identifier))
    }
}

fn contains(names: &Names, identifier: &str) -> bool {
    names
        .binary_search_by(|name| name.as_ref().cmp(identifier))
        .is_ok()
}

fn names_bytes(names: &Names) -> usize {
    names.capacity() * std::mem::size_of::<Box<str>>()
        + names.iter().map(|name| name.len() + 16).sum::<usize>()
}

fn collect(tree: &tree_sitter::Tree, source: &str) -> Option<Names> {
    let mut names = std::collections::BTreeSet::new();
    let mut bytes = 0;
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        // Skipping an error or missing node's subtree prevents accepting
        // identifiers beneath it without rewalking each identifier's parents.
        if !node.is_error() && !node.is_missing() {
            if node.kind() == "identifier"
                || node.kind().ends_with("_identifier")
                || node.kind() == "constant"
            {
                let name = source.get(node.byte_range())?;
                // The old query uses the smallest node containing exactly
                // these bytes, not an outer identifier-shaped wrapper.
                let smallest = tree
                    .root_node()
                    .descendant_for_byte_range(node.start_byte(), node.end_byte())?;
                if !name.is_empty()
                    && (smallest.kind() == "identifier"
                        || smallest.kind().ends_with("_identifier")
                        || smallest.kind() == "constant")
                {
                    if names.insert(name) {
                        bytes += name.len() + 16 + std::mem::size_of::<Box<str>>();
                        if bytes > MAX_FILE_BYTES {
                            return None;
                        }
                    }
                }
            }
            if cursor.goto_first_child() {
                continue;
            }
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                let names = names.into_iter().map(Box::<str>::from).collect::<Names>();
                return (names_bytes(&names) <= MAX_FILE_BYTES).then_some(names);
            }
        }
    }
}

fn checked_identifiers(
    path: &Path,
    file: &request_files::RequestFile,
    source: &str,
    identifiers: &[&str],
    parser: &mut crate::parser::FileParser,
) -> Vec<bool> {
    let Some(language) = crate::parser::language_for_extension(path) else {
        return vec![false; identifiers.len()];
    };
    // Headers try C, C++ and Objective-C; a .c file with the same bytes
    // must not reuse a header's fallback grammar.
    let key = (
        file.digest(),
        language,
        path.extension().is_some_and(|extension| extension == "h"),
    );
    // Borrow the parser only until the first parse returns. The name-table
    // miss and its oversized-table fallback share that exact tree.
    let parser = std::cell::RefCell::new(parser);
    let tree = OnceCell::new();
    let parse_once = || {
        tree.get_or_init(|| {
            waits::timed(waits::SearchWait::Parse, || {
                parser
                    .borrow_mut()
                    .parse_source_text(path, source)
                    .ok()
                    .map(|(tree, _)| tree.clone())
            })
        })
        .as_ref()
    };
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let cached = CACHE
        .get_or_init(|| Cache::new(MAX_BYTES, MAX_ENTRIES))
        .lookup_names(key, || {
            let names = collect(parse_once()?, source)?;
            waits::record_code_references(|counts| {
                counts.names += names.len() as u64;
                counts.bytes += names_bytes(&names) as u64;
            });
            Some(names)
        });
    if let Some((names, _)) = cached.get().expect("name table checked") {
        return identifiers
            .iter()
            .map(|identifier| contains(names, identifier))
            .collect();
    }
    let tree = parse_once();
    identifiers
        .iter()
        .map(|identifier| tree.is_some_and(|tree| reference_in_tree(tree, source, identifier)))
        .collect()
}

/// Determine which input phrases have at least one real code reference.
/// Visiting each candidate path once lets all its inputs share one parse.
pub(super) fn find(facts: &[(&str, bool, Vec<CandidateResult>)]) -> Vec<bool> {
    let mut matched = vec![false; facts.len()];
    let mut by_path: BTreeMap<&Path, (usize, Vec<usize>)> = BTreeMap::new();
    for (i, (_, requires_check, candidates)) in facts.iter().enumerate() {
        if *requires_check {
            for (rank, candidate) in candidates.iter().enumerate() {
                let (first_rank, checks) =
                    by_path.entry(&candidate.path).or_insert((rank, Vec::new()));
                *first_rank = (*first_rank).min(rank);
                checks.push(i);
            }
        }
    }
    let mut paths = by_path.into_iter().collect::<Vec<_>>();
    paths.sort_by_key(|(_, (rank, _))| *rank);
    let work_width = rayon::current_num_threads().max(1);
    let alloc_label = crate::alloc_trace::carry();
    for window in paths.chunks(work_width) {
        // Keep file admission and reads on the calling thread, with its
        // confinement checks and request's file set. Only syntax work moves.
        for (path, (_, checks)) in window {
            // The exact pass found the name in this file. Without a parse it
            // can't be called a mere mention, so the evidence stays.
            if checks.iter().any(|&i| !matched[i])
                && super::parse_preview::is_source_too_large(path)
            {
                checks.iter().for_each(|&i| matched[i] = true);
            }
        }
        let jobs = window
            .iter()
            .filter_map(|(path, (_, checks))| {
                if checks.iter().all(|&i| matched[i]) || search_cancellation_requested() {
                    return None;
                }
                let file = super::parse_preview::read_parse_source(path)?;
                let source = file.utf8()?;
                let checks = checks
                    .iter()
                    .copied()
                    .filter(|&i| !matched[i] && source.contains(facts[i].0))
                    .collect::<Vec<_>>();
                (!checks.is_empty()).then_some((*path, file, checks))
            })
            .collect::<Vec<_>>();
        if jobs.is_empty() {
            continue;
        }
        let results = waits::timed(waits::SearchWait::Rayon, || {
            jobs.par_iter()
                .map(|(path, file, checks)| {
                    let _alloc_label = alloc_label.enter();
                    let timings = waits::begin();
                    let source = file.utf8().expect("only UTF-8 files enter the parse pool");
                    let identifiers = checks.iter().map(|&i| facts[i].0).collect::<Vec<_>>();
                    let found = checked_identifiers(
                        path,
                        file,
                        source,
                        &identifiers,
                        &mut crate::parser::FileParser::new(),
                    );
                    (checks, found, timings.finish())
                })
                .collect::<Vec<_>>()
        });
        for (checks, found, timings) in results {
            if let Some(timings) = timings {
                waits::record_parallel_code_references(&timings);
            }
            for (&i, found) in checks.iter().zip(found) {
                matched[i] |= found;
            }
        }
    }
    matched
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached(
        path: &Path,
        file: &request_files::RequestFile,
        source: &str,
        identifier: &str,
        parser: &mut crate::parser::FileParser,
    ) -> Option<bool> {
        checked_identifiers(path, file, source, &[identifier], parser)
            .into_iter()
            .next()
    }

    #[test]
    fn code_reference_names_match_the_original_byte_predicate() {
        for (extension, source) in [
            ("rs", "use external::ConnectionReset; fn read(x: ConnectionReset) { let lower_case = x; x.ConnectionReset(); } // CommentOnly\nconst TEXT: &str = \"StringOnly\";\nfn broken( { ErrorOnly }"),
            ("ts", "import { ConnectionReset } from 'StringOnly'; const lower_case: ConnectionReset = value; // CommentOnly\nfunction broken( { ErrorOnly"),
            ("py", "from external import ConnectionReset\ndef lower_case(x: ConnectionReset):\n    return x\n# CommentOnly\ns = 'StringOnly'\n"),
            ("rb", "require 'StringOnly'\nConnectionReset = ExternalType.new\n# CommentOnly\ndef lower_case; ConnectionReset; end\n"),
            ("h", "namespace outer { class ConnectionReset {}; } // CommentOnly\n"),
            ("rs", "fn unicode(Éclair: usize) { let lower_case = Éclair; }\n"),
        ] {
            let path = PathBuf::from(format!("fixture.{extension}"));
            let mut parser = crate::parser::FileParser::new();
            let (tree, _) = parser.parse_source_text(&path, source).unwrap();
            let names = collect(tree, source).unwrap();
            let mut saw_true = false;
            let mut saw_false = false;
            for identifier in ["ConnectionReset", "lower_case", "CommentOnly", "StringOnly", "ErrorOnly", "ExternalType", "Éclair", "Connection", "Reset", "value"] {
                let expected = code_reference_in_source(&path, source, identifier, &mut parser);
                saw_true |= expected;
                saw_false |= !expected;
                assert_eq!(names.binary_search_by(|name| name.as_ref().cmp(identifier)).is_ok(), expected, "{extension}: {identifier}");
            }
            assert!(saw_true && saw_false, "fixture.{extension} must exercise both predicate answers");
        }
    }

    #[test]
    fn code_reference_cache_reuses_content_but_separates_grammar_and_edits() {
        let source = "fn CachedParseMarker(x: ExternalCacheType) { x; } // CommentCacheOnly";
        let file = test_bridge::search::unshared_request_file(source.as_bytes().to_vec(), None);
        let mut parser = crate::parser::FileParser::new();
        let before = crate::parser::work_counters::tree_parses();
        assert_eq!(
            cached(
                Path::new("first.rs"),
                &file,
                source,
                "ExternalCacheType",
                &mut parser
            ),
            Some(true)
        );
        let after = crate::parser::work_counters::tree_parses();
        assert_eq!(after, before + 1);
        let mut fresh = crate::parser::FileParser::new();
        assert_eq!(
            cached(
                Path::new("second.rs"),
                &file,
                source,
                "CommentCacheOnly",
                &mut fresh
            ),
            Some(false)
        );
        assert_eq!(crate::parser::work_counters::tree_parses(), after);
        // A Rust-looking name in a Python comment is not a Python identifier.
        let text = "# fn CachedGrammarMarker() {}";
        let bytes = test_bridge::search::unshared_request_file(text.as_bytes().to_vec(), None);
        for extension in ["rs", "py", "h", "c"] {
            let path = PathBuf::from(format!("same.{extension}"));
            assert_eq!(
                cached(&path, &bytes, text, "CachedGrammarMarker", &mut fresh),
                Some(code_reference_in_source(
                    &path,
                    text,
                    "CachedGrammarMarker",
                    &mut parser
                ))
            );
        }
        let changed = "// ExternalCacheType";
        let bytes = test_bridge::search::unshared_request_file(changed.as_bytes().to_vec(), None);
        assert_eq!(
            cached(
                Path::new("first.rs"),
                &bytes,
                changed,
                "ExternalCacheType",
                &mut fresh
            ),
            Some(false)
        );
    }

    #[test]
    fn code_reference_substring_rejection_does_not_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent.rs");
        std::fs::write(&path, "fn unrelated() {} // connection_reset").unwrap();
        let before = crate::parser::work_counters::tree_parses();
        assert!(!identifier_has_code_reference(
            &path,
            "ConnectionReset",
            &mut crate::parser::FileParser::new()
        ));
        assert_eq!(crate::parser::work_counters::tree_parses(), before);
    }

    #[test]
    fn code_reference_parallel_batch_checks_91_cold_files_once() {
        let project = tempfile::tempdir().unwrap();
        let name = "CommentOnlyProbe";
        // Every file needs verification, but the prose mention counts as no
        // code reference. File-specific comments prevent cache hits.
        let function = "fn probe(x: u32) -> u32 { let n = x + 1; n / 2 }\n";
        let body = function.repeat(64 * 1024 / function.len());
        let mut candidates = Vec::new();
        for i in 0..91 {
            let path = project.path().join(format!("fixture_{i}.rs"));
            std::fs::write(&path, format!("// {name} {i}\n{body}")).unwrap();
            candidates.push(CandidateResult::new_exact(
                path,
                None,
                EvidenceDescriptor::for_e1(1, true, false),
            ));
        }
        let timings = waits::begin();
        assert_eq!(find(&[(name, true, candidates)]), [false]);
        let measured = timings.finish().unwrap();
        let parse = measured.slot(waits::SearchWait::Parse);
        assert_eq!(parse.count, 91);
        eprintln!("91 cold 64 KiB reference checks ({} Rayon workers): {:.1} ms wall, {:.1} ms in parsers summed across workers", rayon::current_num_threads(), measured.wall.as_secs_f64() * 1000.0, parse.total.as_secs_f64() * 1000.0);
    }

    #[test]
    fn code_reference_in_source_too_large_to_parse_keeps_its_evidence() {
        let project = tempfile::tempdir().unwrap();
        let name = "ConnectionReset";
        let padding = " ".repeat(super::super::parse_preview::MAX_SOURCE_BYTES as usize);
        for (file, kept) in [("generated.rs", true), ("dump.json", false)] {
            let path = project.path().join(file);
            std::fs::write(&path, format!("\"{name}\"{padding}")).unwrap();
            let exact =
                CandidateResult::new_exact(path, None, EvidenceDescriptor::for_e1(1, true, false));
            assert_eq!(find(&[(name, true, vec![exact])]), [kept], "{file}");
        }
    }

    #[test]
    fn code_reference_cache_single_flights_and_keeps_lru_bounds() {
        let cache = Cache::new(ENTRY_BYTES * 3, 2);
        let builds = AtomicUsize::new(0);
        let key = |n: u8| (blake3::hash(&[n]), crate::parser::LangId::Rust, false);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let cache = &cache;
                let builds = &builds;
                scope.spawn(move || {
                    assert_eq!(
                        cache.lookup(key(0), "Marker", || {
                            builds.fetch_add(1, Ordering::SeqCst);
                            Some(vec![Box::from("Marker")])
                        }),
                        Some(true)
                    )
                });
            }
        });
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        cache.lookup(key(1), "", || Some(Vec::new()));
        cache.lookup(key(0), "Marker", || panic!("LRU hit must reuse names"));
        cache.lookup(key(2), "", || Some(Vec::new()));
        let state = cache.state.lock().unwrap();
        assert!(state.entries.contains_key(&key(0)));
        assert!(!state.entries.contains_key(&key(1)));
        assert!(state.entries.len() <= 2);
        assert!(state.bytes <= ENTRY_BYTES * 3);
    }

    #[test]
    fn code_reference_oversized_name_sets_keep_the_original_fallback() {
        let names = (0..4000).map(|i| format!("Ref{i:04},")).collect::<String>();
        let source = format!("const REFS: &[usize] = &[{names}]; // CommentOnly");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dense.rs");
        std::fs::write(&path, &source).unwrap();
        let file = super::super::parse_preview::read_parse_source(&path).unwrap();
        for _ in 0..2 {
            let mut parser = crate::parser::FileParser::new();
            let before = crate::parser::work_counters::tree_parses();
            let timings = waits::begin();
            assert_eq!(
                checked_identifiers(
                    &path,
                    &file,
                    &source,
                    &["Ref3999", "CommentOnly", "Ref0999"],
                    &mut parser,
                ),
                [true, false, true]
            );
            assert_eq!(crate::parser::work_counters::tree_parses() - before, 1);
            // Count parser calls as well, so FileParser's own tree reuse
            // cannot hide a second call on the oversized-table path.
            assert_eq!(
                timings
                    .finish()
                    .unwrap()
                    .slot(waits::SearchWait::Parse)
                    .count,
                1
            );
        }
    }
}

#[cfg(test)]
pub(super) fn identifier_has_code_reference(
    path: &Path,
    identifier: &str,
    parser: &mut crate::parser::FileParser,
) -> bool {
    let Some(file) = super::parse_preview::read_parse_source(path) else {
        return false;
    };
    let Some(source) = file.utf8() else {
        return false;
    };
    // Search matches may be normalized or variants. They count as code
    // references only if the exact identifier bytes also occur in the source.
    if !source.contains(identifier) {
        return false;
    }
    checked_identifiers(path, &file, source, &[identifier], parser)[0]
}

#[cfg(test)]
fn code_reference_in_source(
    path: &Path,
    source: &str,
    identifier: &str,
    parser: &mut crate::parser::FileParser,
) -> bool {
    let Ok((tree, _)) = parser.parse_source_text(path, source) else {
        return false;
    };
    reference_in_tree(tree, source, identifier)
}

fn reference_in_tree(tree: &tree_sitter::Tree, source: &str, identifier: &str) -> bool {
    source.match_indices(identifier).any(|(start, _)| {
        let end = start + identifier.len();
        let Some(node) = tree.root_node().descendant_for_byte_range(start, end) else {
            return false;
        };
        if node.start_byte() != start
            || node.end_byte() != end
            || !(node.kind() == "identifier"
                || node.kind().ends_with("_identifier")
                || node.kind() == "constant")
        {
            return false;
        }
        let mut ancestor = Some(node);
        while let Some(node) = ancestor {
            if node.is_error() || node.is_missing() {
                return false;
            }
            ancestor = node.parent();
        }
        true
    })
}
