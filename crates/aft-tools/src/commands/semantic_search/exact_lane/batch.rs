use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

use super::*;
use crate::search_index::exact_lane::ExactFileQuery;

impl ExactLane {
    /// Keep a separate memo entry and evidence set for each pass. On a miss,
    /// verify the other missing passes at the same time: a path is read once
    /// regardless of how many of their candidate sets include it.
    pub(crate) fn search_batch(
        &self,
        index: Option<TextIndex<'_>>,
        root: &Path,
        generation: &GenerationToken,
        include_tests: bool,
        queries: &[(&str, ExactEvidenceScope)],
    ) -> Result<Vec<ServeOutcome>, MemoError> {
        let keys = queries
            .iter()
            .map(|(query, scope)| {
                exact_memo_key(
                    index.is_some(),
                    root,
                    generation.clone(),
                    query,
                    include_tests,
                    scope,
                )
            })
            .collect::<Vec<_>>();
        let mut prepared: Vec<Option<VerifiedExactSet>> =
            (0..queries.len()).map(|_| None).collect();
        let mut answers = Vec::with_capacity(queries.len());
        for (i, key) in keys.iter().enumerate() {
            answers.push(self.memo.get_or_verify(key, 0, usize::MAX, || {
                if prepared[i].is_none() {
                    // This key is reserved by get_or_verify. The other sets
                    // are private until their memo lookups accept them.
                    let pending = (i..keys.len())
                        .filter(|&j| {
                            prepared[j].is_none() && (i == j || !self.memo.has_live_entry(&keys[j]))
                        })
                        .collect::<Vec<_>>();
                    self.verify_batch(index, root, include_tests, queries, &pending, &mut prepared);
                }
                Ok(prepared[i]
                    .take()
                    .expect("batch verified the requesting key"))
            })?);
            // A concurrent verifier can supply this answer instead.
            prepared[i] = None;
        }
        Ok(answers)
    }

    fn verify_batch(
        &self,
        index: Option<TextIndex<'_>>,
        root: &Path,
        include_tests: bool,
        queries: &[(&str, ExactEvidenceScope)],
        pending: &[usize],
        output: &mut [Option<VerifiedExactSet>],
    ) {
        let mut fallback = Vec::new();
        let mut by_path: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
        let mut max_file_size = DEFAULT_MAX_FILE_SIZE;
        let include = super::super::folder_scope::candidates(root, include_tests);
        for &i in pending {
            let (query, scope) = &queries[i];
            let Some(index) = index else {
                fallback.push((i, None));
                continue;
            };
            match index.exact_candidate_paths(query, root, &include, scope) {
                Ok((paths, limit)) => {
                    output[i] = Some(empty_set());
                    max_file_size = limit;
                    for path in paths {
                        by_path.entry(path).or_default().push(i);
                    }
                }
                Err(error) => fallback.push((i, Some(error))),
            }
        }

        let verifiers = queries
            .iter()
            .map(|(query, scope)| {
                ExactFileQuery::new(query, *scope == ExactEvidenceScope::Declaration)
            })
            .collect::<Vec<_>>();
        let request = request_files::current();
        for (path, checks) in by_path {
            let mut sets = Vec::with_capacity(checks.len());
            // The checks are inserted in pass order; walk disjoint slots in
            // that order without allocating or cloning their evidence sets.
            let mut next = 0;
            let mut tail = &mut *output;
            for i in checks {
                let (slot, rest) = tail[i - next..].split_first_mut().expect("valid pass slot");
                sets.push((&verifiers[i], slot.as_mut().expect("indexed pass")));
                next = i + 1;
                tail = rest;
            }
            verify_file(&path, request.as_deref(), max_file_size, sets);
        }
        if !fallback.is_empty() {
            self.verify_batch_fallback(root, include_tests, &verifiers, fallback, output);
        }
        for &i in pending {
            if let Some(set) = &mut output[i] {
                set.results.sort_by(score_free_r3_cmp);
            }
        }
    }

    fn verify_batch_fallback(
        &self,
        root: &Path,
        include_tests: bool,
        verifiers: &[ExactFileQuery<'_>],
        fallback: Vec<(usize, Option<std::io::Error>)>,
        output: &mut [Option<VerifiedExactSet>],
    ) {
        let budget = crate::grep_executor::FALLBACK_WALK_BUDGET;
        let deadline = Instant::now() + budget;
        let walk = fallback_files::collect_fallback_files(
            root,
            include_tests,
            self.fallback_file_limit,
            budget,
            deadline,
            false,
        );
        let request = request_files::current();
        let mut passes = fallback
            .into_iter()
            .map(|(i, error)| WalkPass {
                i,
                error,
                set: empty_set(),
                visited: 0,
                reason: (Instant::now() >= deadline).then_some("time limit"),
            })
            .collect::<Vec<_>>();
        for path in &*walk.files {
            for pass in &mut passes {
                if pass.reason.is_none() {
                    pass.reason = if Instant::now() >= deadline {
                        Some("time limit")
                    } else if pass.visited >= self.fallback_file_limit {
                        Some("file limit")
                    } else if pass.set.results.len() >= self.fallback_result_limit {
                        Some("result limit")
                    } else {
                        None
                    };
                }
            }
            if passes.iter().all(|pass| pass.reason.is_some()) {
                break;
            }
            let checks = passes
                .iter_mut()
                .filter(|pass| pass.reason.is_none())
                .map(|pass| (&verifiers[pass.i], &mut pass.set));
            if verify_file(path, request.as_deref(), DEFAULT_MAX_FILE_SIZE, checks) {
                for pass in passes.iter_mut().filter(|pass| pass.reason.is_none()) {
                    pass.visited += 1;
                }
            }
        }
        for mut pass in passes {
            if pass.reason.is_none() && (walk.walk_truncated || walk.skipped_foreign_mounts > 0) {
                pass.reason = Some("enumeration limit or filesystem boundary");
            }
            pass.set.stability_void = matches!(
                pass.reason,
                Some("time limit" | "enumeration limit or filesystem boundary")
            );
            let entries = pass.error.is_none().then_some(walk.entries_visited);
            pass.set.bound_disclosure = fallback_disclosure(
                root,
                pass.reason,
                pass.visited,
                walk.files.len(),
                walk.walk_truncated,
                pass.set.stability_void,
                entries,
            );
            if let Some(error) = pass.error {
                let reason = format!(
                    "Exact index source unavailable: {error}; verified-source fallback used"
                );
                let disclosure = pass.set.bound_disclosure.get_or_insert_with(String::new);
                if !disclosure.is_empty() {
                    disclosure.push_str("; ");
                }
                disclosure.push_str(&reason);
            }
            output[pass.i] = Some(pass.set);
        }
    }
}

struct WalkPass {
    i: usize,
    error: Option<std::io::Error>,
    set: VerifiedExactSet,
    visited: usize,
    reason: Option<&'static str>,
}

fn empty_set() -> VerifiedExactSet {
    VerifiedExactSet {
        results: Vec::new(),
        file_digests: HashMap::new(),
        bound_disclosure: None,
        stability_void: false,
    }
}

fn verify_file<'a, 'q>(
    path: &Path,
    request: Option<&request_files::RequestFiles>,
    max_file_size: u64,
    checks: impl IntoIterator<Item = (&'a ExactFileQuery<'q>, &'a mut VerifiedExactSet)>,
) -> bool
where
    'q: 'a,
{
    let RequestCorpusFile::Eligible {
        file,
        generated,
        fresh,
    } = waits::timed(SearchWait::FileRead, || {
        read_request_corpus_file(request, path, max_file_size)
    })
    else {
        return false;
    };
    let text = file.lossy_text();
    let prepared = OnceCell::new();
    let digest = OnceCell::new();
    let mut matched = false;
    for (verifier, set) in checks {
        if let Some(mut found) = verifier.verify(path, text, || {
            Arc::clone(prepared.get_or_init(|| prepare_exact_text(text, file.digest())))
        }) {
            matched = true;
            set.file_digests.insert(
                path.to_path_buf(),
                digest
                    .get_or_init(|| file.digest().to_hex().to_string())
                    .clone(),
            );
            for candidate in &mut found {
                candidate.evidence.generated = generated;
            }
            set.results.extend(found);
        }
    }
    if fresh && !matched {
        if let Some(request) = request {
            request.release(path);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORDS: [&str; 7] = [
        "QuartzStep",
        "CobaltStage",
        "IrisGate",
        "BirchTurn",
        "AmberRoll",
        "LotusEdge",
        "JadeLoop",
    ];

    #[test]
    fn search_reads_once_seven_overlapping_passes_past_the_file_cache_budget() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let mut index = SearchIndex::empty_ready_for_root(&root);
        let text = format!("// {}\n{}\n", WORDS.join(" "), " ".repeat(165 * 1024));
        let body = text.as_bytes();
        const FILES: usize = 210;
        for i in 0..FILES {
            let path = root.join(format!("fixture_{i}.rs"));
            std::fs::write(&path, body).unwrap();
            index.index_file(&path, body);
        }
        let snapshot = index.snapshot();
        let indexed = Some(TextIndex::Snapshot(&snapshot));
        let query = WORDS.map(|word| (word, ExactEvidenceScope::Phrase));
        let timings = waits::begin();
        let request = request_files::install();
        let result = ExactLane::new()
            .search_batch(
                indexed,
                &root,
                &GenerationToken::new_with_str("fixture"),
                false,
                &query,
            )
            .unwrap();
        drop(request);
        let files = timings.finish().unwrap().files;
        assert_eq!(files.disk_reads, FILES);
        assert_eq!(files.repeat_reads, 0);
        assert!(files.disk_bytes > 32 * 1024 * 1024);
        assert!(result.iter().all(|pass| pass.results.len() == FILES));
    }

    #[test]
    fn search_reads_once_batch_keeps_each_indexed_and_fallback_pass_in_order() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let mut index = SearchIndex::empty_ready_for_root(&root);
        for i in 0..110 {
            let path = root.join(format!("fixture_{i:03}.rs"));
            let text = format!("// {}\n", WORDS[..1 + i % WORDS.len()].join(" "));
            std::fs::write(&path, &text).unwrap();
            index.index_file(&path, text.as_bytes());
        }
        let ready = index.snapshot();
        let building = SearchIndex::new();
        let query = WORDS.map(|word| (word, ExactEvidenceScope::Phrase));
        let generation = GenerationToken::new_with_str("fixture");
        for index in [Some(&index), Some(&building), None] {
            let batch_index = index
                .filter(|index| index.is_ready())
                .map(|_| TextIndex::Snapshot(&ready));
            let timings = waits::begin();
            let request = request_files::install();
            let actual = ExactLane::new()
                .search_batch(batch_index, &root, &generation, false, &query)
                .unwrap();
            drop(request);
            let files = timings.finish().unwrap().files;
            assert_eq!(files.disk_reads, 110);
            assert_eq!(files.repeat_reads, 0);
            for ((word, scope), observed) in query.iter().zip(actual) {
                let expected = ExactLane::new()
                    .search_scoped_index(
                        batch_index,
                        &root,
                        generation.clone(),
                        word,
                        false,
                        0,
                        usize::MAX,
                        None,
                        scope,
                    )
                    .unwrap();
                assert_eq!(observed.results, expected.results, "{word}");
                assert_eq!(
                    observed.bound_disclosure, expected.bound_disclosure,
                    "{word}"
                );
            }
        }
    }
}
