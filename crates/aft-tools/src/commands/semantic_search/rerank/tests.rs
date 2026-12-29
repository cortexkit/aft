use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::onnx::{
    attention_batches_for_lengths, joint_rerank_threads, OnnxReranker, PairScorer, ScorerLoader,
};
use super::*;
use crate::commands::semantic_search::handle_semantic_search;
use crate::config::{Config, RerankConfig};
use crate::context::{AppContext, SemanticIndexStatus};
use crate::parser::TreeSitterProvider;
use crate::protocol::RawRequest;
use aft_engine::test_bridge::search_misc::rerank as bridge;

thread_local! {
    static TEST_BACKEND: RefCell<Option<SelectedBackend>> = const { RefCell::new(None) };
}

fn io_on_this_thread() -> usize {
    bridge::io_on_this_thread()
}

/// The backend a test installed for its own thread, if any.
pub(super) fn test_backend_override() -> Option<SelectedBackend> {
    TEST_BACKEND.with(|slot| slot.borrow().clone())
}

/// Run `body` with `backend` serving every rerank on this thread.
fn with_backend<R>(
    backend: Arc<dyn RerankBackend>,
    fail_closed: bool,
    body: impl FnOnce() -> R,
) -> R {
    TEST_BACKEND.with(|slot| {
        *slot.borrow_mut() = Some(SelectedBackend {
            backend,
            fail_closed,
        })
    });
    let result = body();
    TEST_BACKEND.with(|slot| *slot.borrow_mut() = None);
    result
}

/// Scores a candidate by the number in its file name (`src/file_07.rs` scores
/// 7), so a reranked head is the reverse of name order. Can be told to fail a
/// number of first calls with a given error.
struct NumberedBackend {
    calls: AtomicUsize,
    failures: Mutex<Vec<RerankError>>,
    queries: Mutex<Vec<String>>,
}

impl NumberedBackend {
    fn new(failures: Vec<RerankError>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            failures: Mutex::new(failures),
            queries: Mutex::new(Vec::new()),
        })
    }
}

fn file_number(text: &str) -> f32 {
    // The first line is `path:line`.
    let first_line = text.lines().next().unwrap_or_default();
    let path = first_line
        .rsplit_once(':')
        .map_or(first_line, |(path, _)| path);
    path.rsplit('_')
        .next()
        .and_then(|tail| tail.trim_end_matches(".rs").parse::<f32>().ok())
        .unwrap_or(-1.0)
}

impl RerankBackend for NumberedBackend {
    fn fingerprint(&self) -> RerankFingerprint {
        RerankFingerprint {
            backend: "numbered",
            model: "by-file-number".to_string(),
            revision: "1".to_string(),
        }
    }

    fn max_batch(&self) -> usize {
        usize::MAX
    }

    fn score(
        &self,
        query: &str,
        docs: &[RerankDoc<'_>],
        _deadline: Instant,
    ) -> Result<Vec<f32>, RerankError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.queries.lock().unwrap().push(query.to_string());
        let mut failures = self.failures.lock().unwrap();
        if !failures.is_empty() {
            return Err(failures.remove(0));
        }
        Ok(docs.iter().map(|doc| file_number(doc.text)).collect())
    }
}

// ---- pure ordering rules -------------------------------------------------

#[test]
fn noop_backend_returns_one_score_per_doc() {
    let backend = NoopRerankBackend;
    let docs = [RerankDoc { text: "a" }, RerankDoc { text: "b" }];
    let scores = backend
        .score("q", &docs, Instant::now() + Duration::from_secs(1))
        .expect("noop backend never fails");
    assert_eq!(scores, vec![0.0, 0.0]);
    assert_eq!(backend.fingerprint().backend, "noop");
}

#[test]
fn permutation_orders_by_score_within_segments_and_keeps_ties_stable() {
    // Two exact entries then three non-exact ones. The best non-exact score
    // must not climb above either exact entry.
    let segments = [1, 1, 0, 0, 0];
    let scores = [0.1, 0.9, 5.0, 2.0, 5.0];
    assert_eq!(permutation(&scores, &segments), vec![1, 0, 2, 4, 3]);
}

#[test]
fn permutation_uses_total_order_for_signed_zero() {
    // total_cmp puts +0.0 above -0.0, then the prior order breaks true ties.
    let segments = [0, 0, 0];
    assert_eq!(permutation(&[-0.0, 0.0, 0.0], &segments), vec![1, 2, 0]);
}

#[test]
fn settings_default_to_off_and_clamp_depth_and_timeout() {
    let settings = RerankSettings::resolve(&SearchConfig::default());
    assert_eq!(bridge::backend(&settings), RerankBackendKind::Off);
    assert_eq!(settings.top_n, DEFAULT_TOP_N);
    assert_eq!(settings.timeout, Duration::from_millis(DEFAULT_TIMEOUT_MS));

    let settings = RerankSettings::resolve(&SearchConfig {
        rerank: Some(RerankConfig {
            backend: Some(RerankBackendKind::Onnx),
            top_n: Some(10_000),
            timeout_ms: Some(1),
            ..RerankConfig::default()
        }),
    });
    assert_eq!(settings.top_n, MAX_TOP_N);
    assert_eq!(settings.timeout, Duration::from_millis(MIN_TIMEOUT_MS));
    let settings = RerankSettings::resolve(&SearchConfig {
        rerank: Some(RerankConfig {
            timeout_ms: Some(u64::MAX),
            top_n: Some(0),
            ..RerankConfig::default()
        }),
    });
    assert_eq!(settings.top_n, 1);
    assert_eq!(settings.timeout, Duration::from_millis(MAX_TIMEOUT_MS));
}

#[test]
fn joint_thread_budget_never_starves_or_oversubscribes() {
    // 16 cores: embedder 8, reranker 4.
    assert_eq!(joint_rerank_threads(8, 16, None), 4);
    // 4 cores: embedder 2, reranker 1.
    assert_eq!(joint_rerank_threads(2, 4, None), 1);
    // A 3-CPU quota on a 64-core host: embedder 2, reranker gets the 1 left.
    assert_eq!(joint_rerank_threads(2, 64, Some(3)), 1);
    // One core: the floor of one thread still applies.
    assert_eq!(joint_rerank_threads(1, 1, None), 1);
    // 32 cores: embedder capped at 8, reranker 4.
    assert_eq!(joint_rerank_threads(8, 32, None), 4);
}

#[test]
fn attention_batches_respect_the_budget_and_keep_order() {
    // 100² = 10k units per row; a 25k budget holds two rows.
    let batches = attention_batches_for_lengths(&[100, 100, 100, 100, 100], 25_000);
    assert_eq!(batches, vec![0..2, 2..4, 4..5]);
    // A single over-budget row still gets its own batch.
    let batches = attention_batches_for_lengths(&[10, 1_000, 10], 25_000);
    assert_eq!(batches, vec![0..1, 1..2, 2..3]);
}

// ---- candidate text ------------------------------------------------------

#[test]
fn candidate_excerpt_does_not_visit_the_tail_after_the_budget() {
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("excerpt.rs");
    let short = format!("fn excerpt() {{ /* {} */ }}\r\nsecond\r\n", "é".repeat(700));
    let long = format!("{short}{}", "unused\r\n".repeat(2_000));
    for symbol in [false, true] {
        let render = |source: &str| {
            std::fs::write(&file, source).unwrap();
            let range =
                symbol.then(|| super::super::comparator::SymbolOffsetRange::new(0, source.len()));
            let candidate = CandidateResult::new_exact(
                file.clone(),
                range,
                super::super::evidence_descriptor::EvidenceDescriptor::for_e1(1, true, false),
            );
            EXCERPT_LINES_VISITED.with(|count| count.set(0));
            let text = candidate_text(project.path(), &candidate, "excerpt");
            (text, EXCERPT_LINES_VISITED.with(|count| count.get()))
        };
        let (expected, _) = render(&short);
        let (actual, visited) = render(&long);
        assert_eq!(actual, expected);
        assert!(
            visited <= 2,
            "visited {visited} excerpt lines (symbol={symbol})"
        );
    }
}

#[test]
fn candidate_text_is_bounded_relative_and_repeatable() {
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("src/long.rs");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut source = String::from("fn header() {}\r\n\r\n");
    for line in 0..400 {
        source.push_str(&format!(
            "    let value_{line} = compute_the_answer({line});\r\n"
        ));
    }
    std::fs::write(&file, &source).unwrap();

    let whole = CandidateResult::new_exact(
        file.clone(),
        None,
        super::super::evidence_descriptor::EvidenceDescriptor::for_e1(1, true, false),
    );
    let first = candidate_text(project.path(), &whole, "compute_the_answer");
    let second = candidate_text(project.path(), &whole, "compute_the_answer");
    assert_eq!(first, second);
    assert!(
        first.len() <= CANDIDATE_TEXT_BUDGET_BYTES,
        "{}",
        first.len()
    );
    assert!(
        first.starts_with("src/long.rs:3\ncompute_the_answer\n"),
        "{first}"
    );
    assert!(!first.contains('\r'));
    assert!(!first.contains("\n\n"), "blank lines are skipped");
    // Without a code identifier in the prose, the name line is the file stem.
    let prose_only = candidate_text(project.path(), &whole, "how is the value computed");
    assert_eq!(prose_only.lines().nth(1), Some("long"), "{prose_only}");

    let symbol = CandidateResult::new_exact(
        file.clone(),
        Some(super::super::comparator::SymbolOffsetRange::new(0, 14)),
        super::super::evidence_descriptor::EvidenceDescriptor::for_e1(1, true, false),
    );
    assert_eq!(
        candidate_text(project.path(), &symbol, "anything"),
        "src/long.rs:1\nheader\nfn header() {}"
    );

    // A symbol deep in the file names its own line and declared name, and the
    // first two lines survive a body that fills the budget.
    let decorated = project.path().join("src/decorated.rs");
    let mut source =
        String::from("// leading comment\n\n#[inline]\npub(crate) fn decorated_entry_point() {\n");
    for line in 0..200 {
        source.push_str(&format!(
            "    let value_{line} = compute_the_answer({line});\n"
        ));
    }
    source.push_str("}\n");
    std::fs::write(&decorated, &source).unwrap();
    let start = source.find("#[inline]").unwrap();
    let symbol = CandidateResult::new_exact(
        decorated,
        Some(super::super::comparator::SymbolOffsetRange::new(
            start,
            source.len(),
        )),
        super::super::evidence_descriptor::EvidenceDescriptor::for_e1(1, true, false),
    );
    let text = candidate_text(project.path(), &symbol, "anything");
    assert!(
        text.starts_with("src/decorated.rs:3\ndecorated_entry_point\n#[inline]\n"),
        "{text}"
    );
    assert!(text.len() <= CANDIDATE_TEXT_BUDGET_BYTES, "{}", text.len());
}

// ---- served path ---------------------------------------------------------

#[test]
fn stage2_candidate_line_windows_match_whole_read() {
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("window.rs");
    for invalid in [false, true] {
        let mut source = b"// head\r\n\r\n".to_vec();
        if invalid {
            source.extend_from_slice(b"// invalid \xff\r\n");
        }
        source.extend_from_slice("#[inline]\r\npub fn later_identifier() {\r\n".as_bytes());
        source.extend_from_slice(
            format!("    {} earlier_identifier();\r\n", "é".repeat(40_000)).as_bytes(),
        );
        source.extend_from_slice(b"}\r\nlast\r");
        std::fs::write(&file, &source).unwrap();
        let symbol_start = source
            .windows(9)
            .position(|bytes| bytes == b"#[inline]")
            .unwrap();
        let unicode = source.iter().position(|byte| *byte == 0xc3).unwrap();
        for range in [
            None,
            Some(super::super::comparator::SymbolOffsetRange::new(
                symbol_start,
                source.len(),
            )),
            Some(super::super::comparator::SymbolOffsetRange::new(
                unicode + 1,
                unicode + 17,
            )),
            Some(super::super::comparator::SymbolOffsetRange::new(
                source.len() + 10,
                source.len() + 20,
            )),
        ] {
            let candidate = CandidateResult::new_exact(
                file.clone(),
                range,
                super::super::evidence_descriptor::EvidenceDescriptor::for_e1(1, true, false),
            );
            for prose in [
                "earlier_identifier later_identifier",
                "missing_identifier",
                "how does the last line work",
            ] {
                assert_eq!(
                    streamed_candidate_text(project.path(), &candidate, prose),
                    candidate_text(project.path(), &candidate, prose),
                    "invalid={invalid}, range={range:?}, prose={prose}"
                );
            }
        }
    }
}

#[test]
fn audit1432_candidate_windows_match_cached_whole_source_through_production_large_dispatch() {
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("large-window.rs");
    for megabytes in [5, 9, 15] {
        let mut bytes = b"// padding with unicode \xc3\xa9\r\n".repeat((megabytes << 20) / 28);
        let start = bytes.len();
        bytes.extend_from_slice(
            b"#[inline]\r\npub fn tail_identifier() {\r\n    tail_identifier();\r\n}\r\n",
        );
        assert!(bytes.len() as u64 > crate::large_read_counts::LARGE_READ_BYTES);
        assert!((bytes.len() as u64) < crate::large_read::WHOLE_READ_CEILING);
        std::fs::write(&file, &bytes).unwrap();
        for range in [
            None,
            Some(super::super::comparator::SymbolOffsetRange::new(
                start,
                bytes.len(),
            )),
        ] {
            let candidate = CandidateResult::new_exact(
                file.clone(),
                range,
                super::super::evidence_descriptor::EvidenceDescriptor::for_e1(1, true, false),
            );
            for prose in [
                "tail_identifier",
                "missing_identifier",
                "how does the last function work",
            ] {
                let expected = {
                    let scope = super::super::request_files::install();
                    aft_engine::test_bridge::search_misc::keep_request_file(
                        &scope,
                        &file,
                        bytes.clone(),
                        None,
                    );
                    candidate_text(project.path(), &candidate, prose)
                };
                assert!(super::super::request_files::current().is_none());
                let (streamed, _, largest) =
                    crate::test_allocations::count_bytes_and_largest(|| {
                        candidate_text(project.path(), &candidate, prose)
                    });
                assert!(
                    (largest as u64) < crate::large_read_counts::LARGE_READ_BYTES,
                    "production dispatch retained a whole large file: largest allocation={largest}"
                );
                assert_eq!(
                    streamed, expected,
                    "MiB={megabytes}, range={range:?}, prose={prose}"
                );
            }
        }
    }
}

#[test]
fn candidate_text_reuses_raw_source_without_lossy_matching_or_stale_lines() {
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("raw.rs");
    let whole = CandidateResult::new_exact(
        file.clone(),
        None,
        super::super::evidence_descriptor::EvidenceDescriptor::for_e1(1, true, false),
    );
    std::fs::write(&file, b"// bad: \xff\r\n\r\nfn target_name() {}\r\n").unwrap();
    assert_eq!(
        candidate_text(project.path(), &whole, "target_name"),
        "raw.rs:1\ntarget_name\n// bad: \u{fffd}\nfn target_name() {}"
    );
    std::fs::write(&file, "// valid\r\n\r\nfn target_name() {}\r\n").unwrap();
    assert!(candidate_text(project.path(), &whole, "target_name")
        .starts_with("raw.rs:3\ntarget_name\n"));
    std::fs::write(&file, "fn target_name() {}\n").unwrap();
    assert_eq!(
        candidate_text(project.path(), &whole, "target_name"),
        "raw.rs:1\ntarget_name\nfn target_name() {}"
    );
}

#[test]
fn stage2_candidate_invalid_leading_continuation_boundary_matches_whole() {
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("boundary.rs");
    for prefix in [b"header\r\n".as_slice(), b"".as_slice()] {
        let mut bytes = prefix.to_vec();
        bytes.extend_from_slice(b"\x80\x80fn boundary_name() {}\r\n");
        std::fs::write(&file, &bytes).unwrap();
        for start in prefix.len()..=prefix.len() + 2 {
            let candidate = CandidateResult::new_exact(
                file.clone(),
                Some(super::super::comparator::SymbolOffsetRange::new(
                    start,
                    bytes.len(),
                )),
                super::super::evidence_descriptor::EvidenceDescriptor::for_e1(1, true, false),
            );
            assert_eq!(
                streamed_candidate_text(project.path(), &candidate, "boundary_name"),
                candidate_text(project.path(), &candidate, "boundary_name"),
                "prefix={}, start={start}",
                prefix.len()
            );
        }
    }
}

#[test]
fn stage2_candidate_text_skips_an_oversized_line_outside_symbol_range() {
    use std::io::Write;
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("blob.rs");
    let prefix = b"fn normal_symbol() {}\n";
    let mut writer = std::fs::File::create(&file).unwrap();
    writer.write_all(prefix).unwrap();
    writer.write_all(&vec![b'x'; 17 * 1024 * 1024]).unwrap();
    drop(writer);
    let candidate = CandidateResult::new_exact(
        file.clone(),
        Some(super::super::comparator::SymbolOffsetRange::new(
            0,
            prefix.len(),
        )),
        super::super::evidence_descriptor::EvidenceDescriptor::for_e1(1, true, false),
    );
    let _scope = crate::bounded_io::enter_disclosure_if_absent();
    let text = candidate_text(project.path(), &candidate, "normal_symbol");
    assert_eq!(text, "blob.rs:1\nnormal_symbol");
    let mut reply =
        crate::protocol::Response::success("oversized-window", serde_json::json!({"text":text}));
    crate::bounded_io::disclose_large_read_skips(&mut reply);
    assert_eq!(reply.data["complete"], false);
    assert_eq!(
        reply.data["skipped_files"][0]["file"],
        serde_json::json!(file)
    );
    assert_eq!(
        reply.data["skipped_files"][0]["reason"],
        crate::large_read_counts::WHOLE_READ_SKIP_REASON
    );
}

#[test]
fn audit01_raw_range_survives_crlf_and_invalid_prefix() {
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("raw.rs");
    let mut source = b"// bad: \xff\r\n// second\r\n// third\r\n".to_vec();
    let start = source.len();
    source.extend_from_slice(b"pub fn selected() {\r\n    target();\r\n}\r\n");
    std::fs::write(&file, &source).unwrap();
    let symbol = CandidateResult::new_exact(
        file,
        Some(super::super::comparator::SymbolOffsetRange::new(
            start,
            source.len(),
        )),
        super::super::evidence_descriptor::EvidenceDescriptor::for_e1(1, true, false),
    );
    assert_eq!(
        candidate_text(project.path(), &symbol, "anything"),
        "raw.rs:4\nselected\npub fn selected() {\n    target();\n}"
    );
}

fn page_request(query: &str, top_k: usize, offset: usize) -> RawRequest {
    serde_json::from_value(serde_json::json!({
        "id": "rerank-page-test",
        "command": "semantic_search",
        "query": query,
        "top_k": top_k,
        "offset": offset,
        "hint": "literal",
    }))
    .unwrap()
}

const PROBE: &str = "rerank_probe_token";
/// A prose question about the probe files. The reranker only reorders queries
/// the router classifies as prose, so the served-path tests ask this.
const PROBE_QUESTION: &str = "where is the rerank probe token handled";

/// A lexical-only project with `count` files that all contain the probe.
fn probe_project(count: usize) -> (tempfile::TempDir, AppContext) {
    let project = tempfile::tempdir().unwrap();
    for number in 0..count {
        let file = project.path().join(format!("src/file_{number:02}.rs"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let source = format!("pub fn {PROBE}_{number:02}() {{ /* rerank probe */ }}\n");
        std::fs::write(&file, &source).unwrap();
    }
    let ctx = crate::test_context(
        Box::new(TreeSitterProvider::new()),
        Config {
            project_root: Some(project.path().to_path_buf()),
            ..Config::default()
        },
    );
    *ctx.semantic_index_status()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = SemanticIndexStatus::Disabled;
    aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
    (project, ctx)
}

/// (file names of one page, the serialized response).
fn page(ctx: &AppContext, top_k: usize, offset: usize) -> (Vec<String>, String) {
    page_for(ctx, PROBE_QUESTION, top_k, offset)
}

fn page_for(ctx: &AppContext, query: &str, top_k: usize, offset: usize) -> (Vec<String>, String) {
    let response = handle_semantic_search(&page_request(query, top_k, offset), ctx);
    assert!(response.success, "search failed: {response:?}");
    let value = serde_json::to_value(&response).unwrap();
    let files = value["results"]
        .as_array()
        .map(|results| {
            results
                .iter()
                .map(|result| {
                    Path::new(result["file"].as_str().unwrap())
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect()
        })
        .unwrap_or_default();
    (files, value.to_string())
}

fn stream(ctx: &AppContext, top_k: usize, total: usize) -> Vec<String> {
    let mut all = Vec::new();
    let mut offset = 0;
    while offset < total {
        let (files, _) = page(ctx, top_k, offset);
        if files.is_empty() {
            break;
        }
        all.extend(files);
        offset += top_k;
    }
    all
}

#[test]
fn served_stream_is_identical_across_page_sizes_and_offsets_around_the_head() {
    let (_project, ctx) = probe_project(40);
    let fused = stream(&ctx, 100, 40);
    assert_eq!(fused.len(), 40, "{fused:?}");

    let backend = NumberedBackend::new(Vec::new());
    with_backend(backend.clone(), false, || {
        let reference = stream(&ctx, 100, 40);
        assert_eq!(reference.len(), 40);

        // The head is the fused head, reordered by descending file number;
        // everything below the head keeps its fused position.
        let mut expected_head = fused[..DEFAULT_TOP_N].to_vec();
        expected_head.sort_by(|left, right| {
            file_number(&format!("src/{right}")).total_cmp(&file_number(&format!("src/{left}")))
        });
        assert_eq!(reference[..DEFAULT_TOP_N], expected_head[..]);
        assert_ne!(reference[..DEFAULT_TOP_N], fused[..DEFAULT_TOP_N]);
        assert_eq!(reference[DEFAULT_TOP_N..], fused[DEFAULT_TOP_N..]);

        for top_k in [10, 25, 50] {
            assert_eq!(stream(&ctx, top_k, 40), reference, "topK={top_k}");
        }
        for (top_k, offset) in [
            (5, 15),
            (5, 18),
            (3, 19),
            (2, 20),
            (5, 20),
            (5, 21),
            (1, 19),
        ] {
            let (files, text) = page(&ctx, top_k, offset);
            assert_eq!(
                files,
                reference[offset..offset + top_k],
                "topK={top_k} offset={offset}"
            );
            assert!(!text.contains("rerank skipped"));
        }
    });
    // Every page reused the order computed by the first request.
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.queries.lock().unwrap()[0], PROBE_QUESTION);
}

#[test]
fn a_committed_skip_is_replayed_even_after_the_backend_recovers() {
    let (_project, ctx) = probe_project(30);
    let fused = stream(&ctx, 100, 30);

    let backend = NumberedBackend::new(vec![RerankError::Unavailable("model loading".into())]);
    with_backend(backend.clone(), false, || {
        let (first, text) = page(&ctx, 10, 0);
        assert!(text.contains("rerank skipped: model loading"), "{text}");
        assert_eq!(first, fused[..10]);
        // The backend would now succeed; the page must still continue the
        // fused stream, with the same note.
        let (second, text) = page(&ctx, 10, 10);
        assert!(text.contains("rerank skipped: model loading"), "{text}");
        assert_eq!(second, fused[10..20]);
        assert_eq!(stream(&ctx, 25, 30), fused);
    });
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_committed_order_survives_a_later_backend_failure() {
    let (_project, ctx) = probe_project(30);
    // The first call succeeds and commits an order; later calls would time
    // out (the failures are queued below), but none should be made.
    let backend = NumberedBackend::new(Vec::new());
    let reference = with_backend(backend.clone(), false, || stream(&ctx, 100, 30));
    *backend.failures.lock().unwrap() = vec![RerankError::Timeout; 8];
    with_backend(backend.clone(), false, || {
        for top_k in [7, 10, 30] {
            assert_eq!(stream(&ctx, top_k, 30), reference);
        }
    });
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn default_config_never_reranks_or_notes() {
    let (_project, ctx) = probe_project(25);
    let (_, text) = page(&ctx, 25, 0);
    assert!(!text.contains("rerank skipped"), "{text}");
}

// ---- the head of one canonical list --------------------------------------

fn tiny_list(project: &Path, count: usize) -> CanonicalList {
    use super::super::blocks::{BlockEntry, CanonicalListKey, FrozenBlock};
    use super::super::evidence_descriptor::EvidenceDescriptor;
    let entries = (0..count)
        .map(|index| {
            let path = project.join(format!("src/file_{index:02}.rs"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("fn item_{index}() {{}}\n")).unwrap();
            BlockEntry {
                result: CandidateResult::new_non_exact(
                    path,
                    None,
                    EvidenceDescriptor::for_non_exact(false, false),
                    1.0,
                    1.0,
                    super::super::plan_table::SearchLaneKind::Lexical,
                ),
                tier_index: 0,
                admitted_contributions: Vec::new(),
                lane_attribution: Vec::new(),
                r3_order_index: index,
            }
        })
        .collect();
    CanonicalList {
        key: CanonicalListKey {
            project_root: project.to_path_buf(),
            snapshot_generation: "g1".to_string(),
            normalized_query: "q".to_string(),
            include_tests: false,
            search_folder: None,
            split: None,
        },
        blocks: vec![FrozenBlock {
            tier_index: 0,
            entries,
        }],
    }
}

#[test]
fn audit1432_round4_middle_selection_failure_never_scores_or_commits_and_retries_fresh() {
    for with_request_files in [false, true] {
        let project = tempfile::tempdir().unwrap();
        let mut list = tiny_list(project.path(), 2);
        let path = list.blocks[0].entries[0].result.path.clone();
        let mut source = b"// padding\n".repeat((5 << 20) / 11);
        source.extend_from_slice(b"fn scan_subject() {}\n");
        std::fs::write(&path, &source).unwrap();
        assert!(list.blocks[0]
            .entries
            .iter()
            .all(|entry| entry.result.symbol_range.is_none()));
        let _files = with_request_files.then(super::super::request_files::install);
        let backend = NumberedBackend::new(Vec::new());
        let selected = Ok(SelectedBackend {
            backend: backend.clone(),
            fail_closed: false,
        });
        let prose = "how does scan_subject work";
        let identity = memo_identity(
            &list.key,
            prose,
            None,
            &backend.fingerprint(),
            2,
            list.blocks[0].entries.iter().map(|entry| &entry.result),
        );
        let search = SearchConfig::default();
        let settings = RerankSettings::resolve(&search);
        let request = head_request(&search, project.path(), Some(prose), None);
        let before = names(&list);
        let outcome = aft_engine::test_bridge::search_misc::large_read::with_line_scan_failure(
            crate::large_read::Site::MatchingLine,
            || rerank_block_zero(&mut list, &selected, &settings, &request),
        )
        .unwrap();
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            0,
            "a failure in selection alone must prevent scoring, request cache={with_request_files}"
        );
        assert!(
            memo().lookup(&identity).is_none(),
            "failed selection must not commit an outcome"
        );
        assert_eq!(
            outcome,
            HeadOutcome::Skipped("candidate source incomplete".into())
        );
        assert_eq!(names(&list), before);
        assert_eq!(
            super::super::matching_line_from_source(&path, prose, None)
                .unwrap()
                .0,
            source.iter().filter(|&&byte| byte == b'\n').count() as u32 - 1,
            "a failed request-cache lookup must be retried, not cached as no-match"
        );
        assert_eq!(
            rerank_block_zero(&mut list, &selected, &settings, &request).unwrap(),
            HeadOutcome::Reordered
        );
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            1,
            "retry must compute a fresh outcome"
        );
        assert!(memo().lookup(&identity).is_some());
    }
}

#[test]
fn audit1432_round4_complete_no_match_candidate_still_memoizes() {
    let project = tempfile::tempdir().unwrap();
    let list = tiny_list(project.path(), 2);
    let path = list.blocks[0].entries[0].result.path.clone();
    std::fs::write(
        &path,
        format!("{}\n", "7".repeat(127)).repeat((5 << 20) / 128),
    )
    .unwrap();
    let _files = super::super::request_files::install();
    let backend = NumberedBackend::new(Vec::new());
    let selected = Ok(SelectedBackend {
        backend: backend.clone(),
        fail_closed: false,
    });
    let prose = "how does zqxwv_missing_identifier work";
    let identity = memo_identity(
        &list.key,
        prose,
        None,
        &backend.fingerprint(),
        2,
        list.blocks[0].entries.iter().map(|entry| &entry.result),
    );
    assert!(
        super::super::matching_line_from_source_checked(&path, prose, None)
            .unwrap()
            .is_none()
    );
    let search = SearchConfig::default();
    let settings = RerankSettings::resolve(&search);
    let request = head_request(&search, project.path(), Some(prose), None);
    for _ in 0..2 {
        assert_eq!(
            rerank_block_zero(&mut list.clone(), &selected, &settings, &request).unwrap(),
            HeadOutcome::Reordered
        );
        assert!(memo().lookup(&identity).is_some());
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            1,
            "a complete no-match result must remain memoizable"
        );
    }
}

#[test]
fn audit1432_round3_cancelled_candidate_scan_never_commits_and_next_request_is_fresh() {
    for cancel_pass in [1, 2] {
        let project = tempfile::tempdir().unwrap();
        let mut list = tiny_list(project.path(), 2);
        let path = list.blocks[0].entries[0].result.path.clone();
        let mut source = b"fn scan_subject() {}\n".to_vec();
        source.extend(b"// padding\n".repeat((5 << 20) / 11));
        std::fs::write(&path, &source).unwrap();
        list.blocks[0].entries[0].result.symbol_range =
            Some(super::super::comparator::SymbolOffsetRange::new(0, 20));
        let before = names(&list);
        let backend = NumberedBackend::new(Vec::new());
        let prose = "how does the streamed subject work";
        let identity = memo_identity(
            &list.key,
            prose,
            None,
            &backend.fingerprint(),
            2,
            list.blocks[0].entries.iter().map(|entry| &entry.result),
        );
        assert!(memo().lookup(&identity).is_none());
        let token = crate::executor::JobCancellation::new();
        let worker_token = token.clone();
        let worker_backend = backend.clone();
        let root = project.path().to_path_buf();
        let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            let _token = crate::executor::install_job_cancellation(worker_token);
            let mut pass = 1;
            let mut previous = 0;
            let mut paused = false;
            let outcome = aft_engine::test_bridge::search_misc::large_read::with_step_tap(
                move |read| {
                    if read < previous {
                        pass += 1;
                    }
                    previous = read;
                    if !paused && pass == cancel_pass && read >= 1 << 20 {
                        paused = true;
                        reached_tx.send((pass, read)).unwrap();
                        release_rx.recv_timeout(Duration::from_secs(30)).unwrap();
                    }
                },
                || {
                    let search = SearchConfig::default();
                    rerank_block_zero(
                        &mut list,
                        &Ok(SelectedBackend {
                            backend: worker_backend,
                            fail_closed: false,
                        }),
                        &RerankSettings::resolve(&search),
                        &head_request(&search, &root, Some(prose), None),
                    )
                },
            );
            (list, outcome)
        });
        let (pass, read) = reached_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(pass, cancel_pass);
        assert!(read < source.len() as u64);
        token.request_cancel();
        release_tx.send(()).unwrap();
        let (mut list, _) = worker.join().unwrap();
        assert!(
            memo().lookup(&identity).is_none(),
            "cancelled pass {cancel_pass} established a cross-request memo entry"
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        assert_eq!(names(&list), before);
        let search = SearchConfig::default();
        let outcome = rerank_block_zero(
            &mut list,
            &Ok(SelectedBackend {
                backend: backend.clone(),
                fail_closed: false,
            }),
            &RerankSettings::resolve(&search),
            &head_request(&search, project.path(), Some(prose), None),
        )
        .unwrap();
        assert_eq!(outcome, HeadOutcome::Reordered);
        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            1,
            "the next request must score complete candidates, not replay a cancelled outcome"
        );
        assert!(memo().lookup(&identity).is_some());
    }
}

#[test]
fn audit1432_round3_ceiling_incomplete_candidate_never_commits() {
    let project = tempfile::tempdir().unwrap();
    let mut list = tiny_list(project.path(), 2);
    let path = list.blocks[0].entries[0].result.path.clone();
    let mut source = b"fn scan_subject() {}\n".to_vec();
    source.extend(vec![b'x'; 17 << 20]);
    std::fs::write(path, source).unwrap();
    list.blocks[0].entries[0].result.symbol_range =
        Some(super::super::comparator::SymbolOffsetRange::new(0, 20));
    let backend = NumberedBackend::new(Vec::new());
    let prose = "how does the streamed subject work";
    let identity = memo_identity(
        &list.key,
        prose,
        None,
        &backend.fingerprint(),
        2,
        list.blocks[0].entries.iter().map(|entry| &entry.result),
    );
    let search = SearchConfig::default();
    let _ = rerank_block_zero(
        &mut list,
        &Ok(SelectedBackend {
            backend: backend.clone(),
            fail_closed: false,
        }),
        &RerankSettings::resolve(&search),
        &head_request(&search, project.path(), Some(prose), None),
    );
    assert!(
        memo().lookup(&identity).is_none(),
        "a ceiling-skipped candidate must not be treated as a complete memo input"
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn audit1432_round3_cancelled_backend_result_never_commits() {
    struct CancelAfterScoring {
        backend: Arc<NumberedBackend>,
        token: crate::executor::JobCancellation,
    }
    impl RerankBackend for CancelAfterScoring {
        fn fingerprint(&self) -> RerankFingerprint {
            self.backend.fingerprint()
        }
        fn max_batch(&self) -> usize {
            self.backend.max_batch()
        }
        fn score(
            &self,
            query: &str,
            docs: &[RerankDoc<'_>],
            deadline: Instant,
        ) -> Result<Vec<f32>, RerankError> {
            let scores = self.backend.score(query, docs, deadline);
            self.token.request_cancel();
            scores
        }
    }
    let project = tempfile::tempdir().unwrap();
    let mut list = tiny_list(project.path(), 2);
    let backend = NumberedBackend::new(Vec::new());
    let prose = "how does the scored subject work";
    let identity = memo_identity(
        &list.key,
        prose,
        None,
        &backend.fingerprint(),
        2,
        list.blocks[0].entries.iter().map(|entry| &entry.result),
    );
    let search = SearchConfig::default();
    let token = crate::executor::JobCancellation::new();
    {
        let _token = crate::executor::install_job_cancellation(token.clone());
        let selected = Ok(SelectedBackend {
            backend: Arc::new(CancelAfterScoring {
                backend: backend.clone(),
                token,
            }),
            fail_closed: false,
        });
        let _ = rerank_block_zero(
            &mut list,
            &selected,
            &RerankSettings::resolve(&search),
            &head_request(&search, project.path(), Some(prose), None),
        );
    }
    assert!(
        memo().lookup(&identity).is_none(),
        "cancellation during scoring must be checked again before memo publication"
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    rerank_block_zero(
        &mut list,
        &Ok(SelectedBackend {
            backend: backend.clone(),
            fail_closed: false,
        }),
        &RerankSettings::resolve(&search),
        &head_request(&search, project.path(), Some(prose), None),
    )
    .unwrap();
    assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
}

fn head_request<'a>(
    search: &'a SearchConfig,
    project: &'a Path,
    prose: Option<&'a str>,
    scope: Option<&'a HashSet<PathBuf>>,
) -> RerankRequest<'a> {
    RerankRequest {
        search,
        backend: slot::Installed::Off,
        project_root: project,
        prose,
        public_query: prose.unwrap_or_default(),
        path_scope: scope,
    }
}

fn names(list: &CanonicalList) -> Vec<String> {
    list.entries()
        .map(|entry| {
            entry
                .result
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

#[test]
fn pattern_only_requests_are_never_reranked() {
    let project = tempfile::tempdir().unwrap();
    let mut list = tiny_list(project.path(), 5);
    let before = names(&list);
    let backend = NumberedBackend::new(Vec::new());
    let selected = Ok(SelectedBackend {
        backend: backend.clone(),
        fail_closed: false,
    });
    let search = SearchConfig::default();
    let settings = RerankSettings::resolve(&search);
    for prose in [None, Some(""), Some("   ")] {
        let outcome = rerank_block_zero(
            &mut list,
            &selected,
            &settings,
            &head_request(&search, project.path(), prose, None),
        )
        .unwrap();
        assert_eq!(outcome, HeadOutcome::NotApplicable);
    }
    assert_eq!(names(&list), before);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

/// Scores benchmark pools with the production local ONNX scorer, outside any
/// search deadline. `AFT_RERANK_SCORE_POOLS` names a JSON list of
/// `{"query", "texts"}` objects and `AFT_RERANK_SCORE_OUTPUT` the file the
/// results are written to: the scores (one list per pool, in input order),
/// the session build time, wall and CPU time per pool, and the process's peak
/// resident memory. `AFT_RERANK_ONNX_TEST_CACHE_DIR` must hold
/// gte-reranker-modernbert-base at the commit pinned in `onnx::ALLOWED_MODELS`
/// (it is downloaded there when missing). Runs only when all three are set.
///
/// For the hardware experiment, `AFT_RERANK_SCORE_COREML` (`ALL`,
/// `CPU_AND_GPU`, `CPU_AND_NE` or `CPU_ONLY`) runs the graph through Core ML,
/// `AFT_RERANK_SCORE_BUCKETS=1` pads every inference to a bucketed length
/// and batch,
/// `AFT_RERANK_SCORE_FIXED_SHAPE=BATCHxLENGTH` declares one static input
/// shape and pads every inference to it,
/// `AFT_RERANK_SCORE_PROFILE` names an ONNX Runtime profile file prefix (it
/// slows every call, so time runs without it), and `AFT_RERANK_SCORE_LIMIT`
/// scores only the first N pools.
#[cfg(unix)]
#[test]
fn score_pools_with_local_onnx_when_asked() {
    use ort::ep::coreml::ComputeUnits;
    let (Some(input), Some(output), Some(cache_dir)) = (
        std::env::var_os("AFT_RERANK_SCORE_POOLS"),
        std::env::var_os("AFT_RERANK_SCORE_OUTPUT"),
        std::env::var_os("AFT_RERANK_ONNX_TEST_CACHE_DIR").map(PathBuf::from),
    ) else {
        return;
    };
    #[derive(serde::Deserialize)]
    struct Pool {
        query: String,
        texts: Vec<String>,
    }
    let coreml = std::env::var("AFT_RERANK_SCORE_COREML")
        .ok()
        .map(|units| match units.as_str() {
            "ALL" => ComputeUnits::All,
            "CPU_AND_GPU" => ComputeUnits::CPUAndGPU,
            "CPU_AND_NE" => ComputeUnits::CPUAndNeuralEngine,
            "CPU_ONLY" => ComputeUnits::CPUOnly,
            other => panic!("unknown Core ML compute units {other}"),
        });
    let profile_prefix = std::env::var("AFT_RERANK_SCORE_PROFILE")
        .ok()
        .map(|prefix| &*Box::leak(prefix.into_boxed_str()));
    let tuning = onnx::experimental_tuning(
        coreml,
        std::env::var("AFT_RERANK_SCORE_BUCKETS").is_ok_and(|value| value == "1"),
        profile_prefix,
        std::env::var("AFT_RERANK_SCORE_FIXED_SHAPE")
            .ok()
            .map(|value| {
                let (batch, length) = value.split_once('x').expect("BATCHxLENGTH");
                (batch.parse().unwrap(), length.parse().unwrap())
            }),
    );
    let pools: Vec<Pool> = serde_json::from_slice(&std::fs::read(input).unwrap()).unwrap();
    let limit = std::env::var("AFT_RERANK_SCORE_LIMIT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(pools.len());
    let pools = &pools[..limit.min(pools.len())];
    let model = onnx::find_allowed_model("gte-reranker-modernbert-base").unwrap();
    let files = onnx::provision_model_files_in(model, &cache_dir).expect("provision pinned model");
    let started = Instant::now();
    let mut scorer =
        onnx::OnnxPairScorer::load_with(model.name(), &files, onnx::rerank_intra_threads(), tuning)
            .expect("load model");
    let build_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut scores = Vec::new();
    let mut timings = Vec::new();
    for pool in pools {
        let cpu = process_cpu_seconds();
        let started = Instant::now();
        scores.push(
            scorer
                .score_pairs(
                    &pool.query,
                    &pool.texts,
                    Instant::now() + Duration::from_secs(600),
                )
                .unwrap(),
        );
        timings.push(serde_json::json!({
            "wall_ms": started.elapsed().as_secs_f64() * 1000.0,
            "cpu_s": process_cpu_seconds() - cpu,
        }));
    }
    let profile = profile_prefix.map(|_| scorer.end_profiling().unwrap());
    // SAFETY: getrusage only writes the struct it is given.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    std::fs::write(
        output,
        serde_json::to_vec(&serde_json::json!({
            "tuning": format!("{tuning:?}"),
            "build_ms": build_ms,
            "timings": timings,
            // ru_maxrss is in bytes on macOS and kilobytes on Linux.
            "max_rss_raw": usage.ru_maxrss,
            "profile": profile,
            "scores": scores,
        }))
        .unwrap(),
    )
    .unwrap();
}

/// Prints the execution providers the loaded ONNX Runtime library reports.
/// Runs only when `AFT_RERANK_PRINT_PROVIDERS` is set (it loads the runtime
/// named by `ORT_DYLIB_PATH`).
#[test]
fn print_onnx_runtime_providers_when_asked() {
    if std::env::var_os("AFT_RERANK_PRINT_PROVIDERS").is_none() {
        return;
    }
    crate::semantic_index::pre_validate_onnx_runtime().expect("onnx runtime");
    let api = ort::api();
    let mut providers: *mut *mut std::ffi::c_char = std::ptr::null_mut();
    let mut count: std::ffi::c_int = 0;
    // SAFETY: the runtime fills a list it owns and frees it in the release
    // call below; each entry is a NUL-terminated name.
    unsafe {
        let status = (api.GetAvailableProviders)(&mut providers, &mut count);
        assert!(status.0.is_null(), "GetAvailableProviders failed");
        for index in 0..count as isize {
            let name = std::ffi::CStr::from_ptr(*providers.offset(index));
            println!("provider\t{}", name.to_string_lossy());
        }
        let _ = (api.ReleaseAvailableProviders)(providers, count);
    }
}

/// Prints the reranker gate's decision for each query in the JSON list named
/// by `AFT_RERANK_GATE_QUERIES`, one line per query: `prose` or `skip`, the
/// query, the router's shape and the query-shape kind, so a benchmark can
/// label its rows with the live classification. Runs only when the variable
/// is set.
#[test]
fn print_gate_decisions_when_asked() {
    let Some(path) = std::env::var_os("AFT_RERANK_GATE_QUERIES") else {
        return;
    };
    let queries: Vec<String> =
        serde_json::from_slice(&std::fs::read(path).unwrap()).expect("a JSON list of strings");
    for query in queries {
        let decision = if is_prose_query(&query) {
            "prose"
        } else {
            "skip"
        };
        let (shape, _) = crate::commands::semantic_search::planner::install_defaults()
            .classify(&super::super::extensions::RawQuery::new(&query));
        let kind = crate::query_shape::classify(&query).kind;
        println!(
            "gate\t{decision}\t{}\t{shape:?}\t{kind:?}",
            serde_json::to_string(&query).unwrap()
        );
    }
}

#[test]
fn only_queries_the_router_reads_as_prose_are_reranked() {
    for prose in [
        // natural language
        "where is the session cache invalidated",
        // mixed: prose words around a code identifier
        "how does LSPManager handle a timeout",
        // short mixed and short natural language
        "LSPManager initialization timeout",
        "permanent key dict",
        "process group already terminated",
    ] {
        assert!(is_prose_query(prose), "{prose} should be reranked");
    }
    for not_prose in [
        "useState",
        "handle_grep",
        "LSPManager",
        "crates/aft/src/commands/grep.rs",
        "ERR_PNPM_",
        r"fn\s+parse_\w+",
        "remove_file|Error",
        "\"exact phrase here\"",
    ] {
        assert!(
            !is_prose_query(not_prose),
            "{not_prose} should not be reranked"
        );
    }
    // Prose the router reads as a code literal or a log excerpt still has prose.
    for prose in [
        "subc module drain on shutdown: what does it wait for (lsp shutdown, watcher stop)",
        "profile sample file removed on symbolization failure download error decoding",
    ] {
        assert!(is_prose_query(prose), "{prose} should be reranked");
    }
}

#[test]
fn a_query_that_is_not_prose_never_reaches_the_backend() {
    let project = tempfile::tempdir().unwrap();
    let mut list = tiny_list(project.path(), 5);
    let before = names(&list);
    let backend = NumberedBackend::new(Vec::new());
    let selected = Ok(SelectedBackend {
        backend: backend.clone(),
        fail_closed: false,
    });
    let search = SearchConfig::default();
    let settings = RerankSettings::resolve(&search);
    for query in ["item_3", "src/file_03.rs", r"item_\d+"] {
        let outcome = rerank_block_zero(
            &mut list,
            &selected,
            &settings,
            &head_request(&search, project.path(), Some(query), None),
        )
        .unwrap();
        assert_eq!(outcome, HeadOutcome::NotApplicable, "{query}");
    }
    assert_eq!(names(&list), before);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn an_identifier_search_keeps_the_fused_order_and_carries_no_note() {
    let (_project, ctx) = probe_project(30);
    let fused = (0..3)
        .flat_map(|page_index| page_for(&ctx, PROBE, 10, page_index * 10).0)
        .collect::<Vec<_>>();
    assert!(!fused.is_empty());
    // A backend that would fail every call: if the search reached it, the
    // response would carry a skip note.
    let backend = NumberedBackend::new(vec![RerankError::Timeout; 8]);
    with_backend(backend.clone(), false, || {
        let mut served = Vec::new();
        for page_index in 0..3 {
            let (files, text) = page_for(&ctx, PROBE, 10, page_index * 10);
            assert!(!text.contains("rerank skipped"), "{text}");
            served.extend(files);
        }
        assert_eq!(served, fused);
    });
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_quoted_literal_is_not_reranked_after_its_route_strips_the_quotes() {
    // The code-literal route removes the quotes and ranks the phrase inside,
    // which reads as prose; the gate must still see the quoted query.
    let (_project, ctx) = probe_project(30);
    let quoted = "\"rerank probe token handled\"";
    let (fused, _) = page_for(&ctx, quoted, 30, 0);
    assert!(!fused.is_empty());
    let backend = NumberedBackend::new(vec![RerankError::Timeout; 8]);
    with_backend(backend.clone(), false, || {
        let (served, text) = page_for(&ctx, quoted, 30, 0);
        assert!(!text.contains("rerank skipped"), "{text}");
        assert_eq!(served, fused);
    });
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn exact_entries_keep_their_order_and_positions_and_only_non_exact_entries_move() {
    use super::super::evidence_descriptor::EvidenceDescriptor;
    let project = tempfile::tempdir().unwrap();
    let mut list = tiny_list(project.path(), 6);
    for index in [0, 2] {
        let entry = &mut list.blocks[0].entries[index];
        entry.result = CandidateResult::new_exact(
            entry.result.path.clone(),
            None,
            EvidenceDescriptor::for_e1(1, true, false),
        );
    }
    let backend = NumberedBackend::new(Vec::new());
    let selected = Ok(SelectedBackend {
        backend: backend.clone(),
        fail_closed: false,
    });
    let search = SearchConfig::default();
    let settings = RerankSettings::resolve(&search);
    let outcome = rerank_block_zero(
        &mut list,
        &selected,
        &settings,
        &head_request(
            &search,
            project.path(),
            Some("where are the items made"),
            None,
        ),
    )
    .unwrap();
    assert_eq!(outcome, HeadOutcome::Reordered);
    // The backend prefers high file numbers: the four non-exact entries are
    // reversed among the positions they held; the exact ones never move.
    assert_eq!(
        names(&list),
        [
            "file_00.rs",
            "file_05.rs",
            "file_02.rs",
            "file_04.rs",
            "file_03.rs",
            "file_01.rs"
        ]
    );
    let indices = list
        .entries()
        .map(|entry| entry.r3_order_index)
        .collect::<Vec<_>>();
    assert_eq!(indices, (0..6).collect::<Vec<_>>());
    // One backend call scored the four non-exact entries.
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn path_scope_preference_is_kept_by_the_reorder() {
    let project = tempfile::tempdir().unwrap();
    let mut list = tiny_list(project.path(), 6);
    // Files 00..02 are in scope and lead; the backend prefers high numbers,
    // which are out of scope, so they may only reorder among themselves.
    let scope = (0..3)
        .map(|index| project.path().join(format!("src/file_{index:02}.rs")))
        .collect::<HashSet<_>>();
    let selected = Ok(SelectedBackend {
        backend: NumberedBackend::new(Vec::new()),
        fail_closed: false,
    });
    let search = SearchConfig::default();
    let settings = RerankSettings::resolve(&search);
    rerank_block_zero(
        &mut list,
        &selected,
        &settings,
        &head_request(
            &search,
            project.path(),
            Some("which files are in scope here"),
            Some(&scope),
        ),
    )
    .unwrap();
    assert_eq!(
        names(&list),
        [
            "file_02.rs",
            "file_01.rs",
            "file_00.rs",
            "file_05.rs",
            "file_04.rs",
            "file_03.rs"
        ]
    );
    let indices = list
        .entries()
        .map(|entry| entry.r3_order_index)
        .collect::<Vec<_>>();
    assert_eq!(indices, (0..6).collect::<Vec<_>>());
}

#[test]
fn a_fail_closed_backend_turns_a_miss_into_a_search_error() {
    let project = tempfile::tempdir().unwrap();
    let mut list = tiny_list(project.path(), 4);
    let pack = fixture::FixturePack::empty(&RerankFingerprint {
        backend: "onnx",
        model: "bge-reranker-base".to_string(),
        revision: "r".to_string(),
    });
    let selected = Ok(SelectedBackend {
        backend: Arc::new(fixture::FixtureBackend::from_pack(&pack)),
        fail_closed: true,
    });
    let search = SearchConfig::default();
    let settings = RerankSettings::resolve(&search);
    let error = rerank_block_zero(
        &mut list,
        &selected,
        &settings,
        &head_request(
            &search,
            project.path(),
            Some("where is the fixture miss reported"),
            None,
        ),
    )
    .expect_err("a fixture miss must fail the search");
    assert!(error.contains("no recorded score"), "{error}");
}

#[test]
fn recorder_captures_scores_that_the_fixture_backend_then_replays() {
    let project = tempfile::tempdir().unwrap();
    let pack_path = project.path().join("pack.json");
    let live = NumberedBackend::new(Vec::new());
    let recorder = fixture::recording(live.clone(), pack_path.clone());
    let search = SearchConfig::default();
    let settings = RerankSettings::resolve(&search);

    let mut recorded_list = tiny_list(project.path(), 5);
    rerank_block_zero(
        &mut recorded_list,
        &Ok(SelectedBackend {
            backend: recorder,
            fail_closed: false,
        }),
        &settings,
        &head_request(
            &search,
            project.path(),
            Some("where are the recorded scores kept"),
            None,
        ),
    )
    .unwrap();

    let pack = fixture::FixturePack::load(&pack_path).unwrap();
    assert_eq!(fixture::scores(&pack).len(), 5);
    assert_eq!(fixture::fingerprint_backend(&pack), "numbered");
    assert_eq!(fixture::text_policy(&pack), TEXT_POLICY_REVISION);

    // Replaying the recorded scores from the pack gives the same order without
    // calling the live backend.
    let mut replayed_list = tiny_list(project.path(), 5);
    replayed_list.key.snapshot_generation = "g2".to_string();
    rerank_block_zero(
        &mut replayed_list,
        &Ok(SelectedBackend {
            backend: Arc::new(fixture::FixtureBackend::from_pack(&pack)),
            fail_closed: true,
        }),
        &settings,
        &head_request(
            &search,
            project.path(),
            Some("where are the recorded scores kept"),
            None,
        ),
    )
    .unwrap();
    assert_eq!(names(&replayed_list), names(&recorded_list));
    assert_eq!(live.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn invalid_backend_configuration_fails_build_with_a_reason() {
    let inputs = |rerank: RerankConfig| {
        slot::BuildInputs::new_for_test(
            SearchConfig {
                rerank: Some(rerank),
            },
            Default::default(),
            false,
            false,
            None,
            0,
        )
    };
    for (backend, reason) in [
        (
            RerankBackendKind::Remote,
            "remote rerank endpoint is required",
        ),
        (
            RerankBackendKind::Synapse,
            "Synapse reranking is daemon-only; run AFT under subc with Synapse registered",
        ),
    ] {
        let built = bridge::build_backend(&inputs(RerankConfig {
            backend: Some(backend),
            ..RerankConfig::default()
        }));
        assert_eq!(built.err().as_deref(), Some(reason));
    }
    let built = bridge::build_backend(&inputs(RerankConfig {
        backend: Some(RerankBackendKind::Onnx),
        model: Some("some-other-model".to_string()),
        ..RerankConfig::default()
    }));
    assert!(built.err().unwrap().contains("unsupported rerank model"));
    assert!(bridge::build_backend(&inputs(RerankConfig::default()))
        .unwrap()
        .is_none());
}

// ---- the backend slot ----------------------------------------------------

fn onnx_inputs(model: Option<&str>) -> slot::BuildInputs {
    slot::BuildInputs::new_for_test(
        SearchConfig {
            rerank: Some(RerankConfig {
                backend: Some(RerankBackendKind::Onnx),
                model: model.map(str::to_string),
                ..RerankConfig::default()
            }),
        },
        Default::default(),
        false,
        false,
        None,
        0,
    )
}

fn numbered_selected() -> SelectedBackend {
    SelectedBackend {
        backend: NumberedBackend::new(Vec::new()),
        fail_closed: false,
    }
}

fn wait_for(mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "condition never held"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn is_ready(installed: &slot::Installed) -> bool {
    matches!(installed, slot::Installed::Ready(_))
}

#[test]
fn the_search_path_reads_the_slot_without_io_and_never_builds_on_its_thread() {
    let search_thread = std::thread::current().id();
    let built_on_search_thread = Arc::new(AtomicUsize::new(0));
    let builds = Arc::new(AtomicUsize::new(0));
    let constructor: bridge::Constructor = {
        let built_on_search_thread = built_on_search_thread.clone();
        let builds = builds.clone();
        Arc::new(move |inputs: &slot::BuildInputs| {
            builds.fetch_add(1, Ordering::SeqCst);
            if std::thread::current().id() == search_thread {
                built_on_search_thread.fetch_add(1, Ordering::SeqCst);
            }
            // Stands in for real construction, which does I/O.
            note_io();
            match bridge::backend(&RerankSettings::resolve(bridge::search(inputs))) {
                RerankBackendKind::Off => Ok(None),
                _ => Ok(Some(numbered_selected())),
            }
        })
    };
    let mut all_inputs = vec![slot::BuildInputs::new_for_test(
        SearchConfig::default(),
        Default::default(),
        false,
        false,
        None,
        0,
    )];
    for backend in [
        RerankBackendKind::Off,
        RerankBackendKind::Onnx,
        RerankBackendKind::Remote,
        RerankBackendKind::Synapse,
    ] {
        for under_subc in [false, true] {
            all_inputs.push(slot::BuildInputs::new_for_test(
                SearchConfig {
                    rerank: Some(RerankConfig {
                        backend: Some(backend),
                        ..RerankConfig::default()
                    }),
                },
                Default::default(),
                under_subc,
                false,
                None,
                0,
            ));
        }
    }
    for model in onnx::ALLOWED_MODELS.iter().map(|model| model.name()) {
        all_inputs.push(onnx_inputs(Some(model)));
    }

    let before = io_on_this_thread();
    for inputs in all_inputs {
        let slot = bridge::slot_with_constructor(constructor.clone());
        let off = bridge::backend(&RerankSettings::resolve(bridge::search(&inputs)))
            == RerankBackendKind::Off;
        // First read: an unseen config starts a build and reads as not ready
        // (or off). The build runs on another thread and can finish before
        // `read` re-reads the slot, so `Ready` is also correct here, but only
        // once that build has run.
        let builds_before = builds.load(Ordering::SeqCst);
        match slot.read(inputs.clone()) {
            slot::Installed::Off => assert!(off),
            slot::Installed::NotReady(_) => assert!(!off),
            slot::Installed::Ready(_) => assert!(
                !off && builds.load(Ordering::SeqCst) > builds_before,
                "installed before any build ran"
            ),
        }
        if !off {
            wait_for(|| is_ready(&slot.read(inputs.clone())));
            // Everything the search path asks of an installed backend.
            let slot::Installed::Ready(selected) = slot.read(inputs.clone()) else {
                unreachable!()
            };
            let first = selected.backend.fingerprint();
            let _ = selected.backend.max_batch();
            assert_eq!(selected.backend.fingerprint(), first);
        }
    }
    assert_eq!(io_on_this_thread(), before, "the search path reached I/O");
    assert_eq!(built_on_search_thread.load(Ordering::SeqCst), 0);
    assert!(builds.load(Ordering::SeqCst) > 0);
}

#[test]
fn a_failed_build_is_retried_with_backoff_and_a_success_installs_a_new_instance() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let constructor: bridge::Constructor = {
        let attempts = attempts.clone();
        Arc::new(move |_: &slot::BuildInputs| {
            if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                Err("server not reachable".to_string())
            } else {
                Ok(Some(numbered_selected()))
            }
        })
    };
    let slot = slot::BackendSlot::default();
    slot.set_constructor_for_test(constructor, Duration::from_millis(5));
    let inputs = onnx_inputs(None);
    slot.reconcile(inputs.clone());
    wait_for(|| is_ready(&slot.read(inputs.clone())));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    // A constructor that always fails is tried a bounded number of times and
    // leaves the slot not ready, with the last reason.
    let attempts = Arc::new(AtomicUsize::new(0));
    let constructor: bridge::Constructor = {
        let attempts = attempts.clone();
        Arc::new(move |_: &slot::BuildInputs| {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err("still down".to_string())
        })
    };
    let slot = slot::BackendSlot::default();
    slot.set_constructor_for_test(constructor, Duration::from_millis(1));
    slot.reconcile(inputs.clone());
    wait_for(|| attempts.load(Ordering::SeqCst) == bridge::MAX_BUILD_ATTEMPTS as usize);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        bridge::MAX_BUILD_ATTEMPTS as usize
    );
    match slot.read(inputs) {
        slot::Installed::NotReady(reason) => assert_eq!(reason, "still down"),
        _ => panic!("a failed build must leave the slot not ready"),
    }
}

#[test]
fn a_build_for_superseded_inputs_is_discarded() {
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let constructor: bridge::Constructor = {
        let gate = gate.clone();
        Arc::new(move |inputs: &slot::BuildInputs| {
            if bridge::model(&RerankSettings::resolve(bridge::search(inputs))) == Some("slow") {
                let (open, changed) = &*gate;
                let mut open = open.lock().unwrap();
                while !*open {
                    open = changed.wait(open).unwrap();
                }
            }
            Ok(Some(numbered_selected()))
        })
    };
    let slot = bridge::slot_with_constructor(constructor);
    slot.reconcile(onnx_inputs(Some("slow")));
    let current = onnx_inputs(Some("fast"));
    slot.reconcile(current.clone());
    wait_for(|| is_ready(&slot.read(current.clone())));
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    std::thread::sleep(Duration::from_millis(50));
    // The slow build finished last but belonged to superseded inputs.
    assert!(is_ready(&slot.read(current)));
}

#[test]
fn a_slow_build_never_delays_a_search_and_searches_skip_until_it_is_installed() {
    let (_project, ctx) = probe_project(30);
    let fused = stream(&ctx, 100, 30);

    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let backend = NumberedBackend::new(Vec::new());
    let constructor: bridge::Constructor = {
        let gate = gate.clone();
        let backend = backend.clone();
        Arc::new(move |_: &slot::BuildInputs| {
            let (open, changed) = &*gate;
            let mut open = open.lock().unwrap();
            while !*open {
                // Bounded so a broken test cannot hang the suite.
                let (next, timeout) = changed.wait_timeout(open, Duration::from_secs(30)).unwrap();
                open = next;
                if timeout.timed_out() {
                    break;
                }
            }
            Ok(Some(SelectedBackend {
                backend: backend.clone(),
                fail_closed: false,
            }))
        })
    };
    ctx.rerank_slot()
        .set_constructor_for_test(constructor, Duration::from_millis(5));
    ctx.update_config(|config| {
        config.search.rerank = Some(RerankConfig {
            backend: Some(RerankBackendKind::Onnx),
            ..RerankConfig::default()
        });
    });

    let started = Instant::now();
    let (first, text) = page(&ctx, 10, 0);
    let (second, _) = page(&ctx, 10, 10);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "a search waited for the backend build"
    );
    assert!(text.contains("rerank skipped: backend not ready"), "{text}");
    assert_eq!(first, fused[..10]);
    assert_eq!(second, fused[10..20]);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);

    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    wait_for(|| is_ready(&installed_backend(&ctx)));
    let reranked = stream(&ctx, 100, 30);
    let mut expected_head = fused[..DEFAULT_TOP_N].to_vec();
    expected_head.sort_by(|left, right| {
        file_number(&format!("src/{right}")).total_cmp(&file_number(&format!("src/{left}")))
    });
    assert_eq!(reranked[..DEFAULT_TOP_N], expected_head[..]);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn onnx_fingerprints_carry_the_pinned_commit() {
    let mut names = HashSet::new();
    let is_hex = |value: &str, len: usize| {
        value.len() == len
            && value
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    };
    for model in onnx::ALLOWED_MODELS {
        assert!(
            names.insert(model.name()),
            "duplicate model {}",
            model.name()
        );
        assert!(is_hex(model.commit(), 40), "{} commit", model.name());
        for file in std::iter::once(model.model_file())
            .chain(model.extra_files())
            .chain([model.tokenizer_file()])
        {
            assert!(
                is_hex(file.sha256(), 64),
                "{} {}",
                model.name(),
                file.path()
            );
        }
        let fingerprint = onnx::shared_onnx_reranker(Some(model.name()))
            .unwrap()
            .fingerprint();
        assert_eq!(fingerprint.backend, "onnx");
        assert_eq!(fingerprint.model, model.name());
        assert_eq!(fingerprint.revision, model.commit());
    }
    assert!(names.contains(onnx::DEFAULT_MODEL));
}

#[test]
fn a_cached_file_with_the_wrong_hash_is_refused_and_deleted() {
    let cache = tempfile::tempdir().unwrap();
    let model = onnx::find_allowed_model("gte-reranker-modernbert-base").unwrap();
    let snapshot = onnx::pinned_snapshot_dir(cache.path(), model);
    std::fs::create_dir_all(snapshot.join("onnx")).unwrap();
    // hf-hub stores content in a blob store and links the snapshot to it; the
    // blob behind a bad file must go too.
    let blobs = cache.path().join("blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    let blob = blobs.join("tampered");
    std::fs::write(&blob, b"not the pinned model").unwrap();
    let model_path = snapshot.join("onnx/model.onnx");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&blob, &model_path).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(&blob, &model_path).unwrap();
    std::fs::write(snapshot.join("tokenizer.json"), b"{}").unwrap();

    let error = onnx::verify_pinned_files(&snapshot, model).expect_err("a wrong hash is refused");
    assert!(
        error.contains("onnx/model.onnx") && error.contains("deleted"),
        "{error}"
    );
    assert!(!model_path.exists() && std::fs::symlink_metadata(&model_path).is_err());
    #[cfg(unix)]
    assert!(!blob.exists(), "the blob behind the bad file is deleted");
}

/// The download reuses any file still in the snapshot, so one check must
/// delete every bad file, including when another file is missing; otherwise a
/// single download pass cannot repair the model.
#[test]
fn every_bad_cached_file_is_deleted_in_one_check() {
    let model = onnx::find_allowed_model("gte-reranker-modernbert-base").unwrap();
    for model_cached in [true, false] {
        let cache = tempfile::tempdir().unwrap();
        let snapshot = onnx::pinned_snapshot_dir(cache.path(), model);
        std::fs::create_dir_all(snapshot.join("onnx")).unwrap();
        let model_path = snapshot.join("onnx/model.onnx");
        let tokenizer_path = snapshot.join("tokenizer.json");
        if model_cached {
            std::fs::write(&model_path, b"not the pinned model").unwrap();
        }
        std::fs::write(&tokenizer_path, b"{}").unwrap();

        onnx::verify_pinned_files(&snapshot, model).expect_err("bad files are refused");

        assert!(!model_path.exists(), "model cached: {model_cached}");
        assert!(
            !tokenizer_path.exists(),
            "the bad tokenizer survived (model cached: {model_cached})"
        );
    }
}

// ---- ONNX worker lifecycle (fake scorer) -------------------------------

struct CountingScorer {
    computed: Arc<AtomicUsize>,
    delay: Duration,
}

impl PairScorer for CountingScorer {
    fn score_pairs(
        &mut self,
        _query: &str,
        docs: &[String],
        _deadline: Instant,
    ) -> Result<Vec<f32>, RerankError> {
        // Counted when inference starts, so a test can tell a dropped request
        // from one that was computed after its caller gave up.
        self.computed.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        Ok(docs.iter().map(|doc| doc.len() as f32).collect())
    }
}

fn fake_onnx(delay: Duration, loads: Arc<AtomicUsize>, computed: Arc<AtomicUsize>) -> OnnxReranker {
    let loader: ScorerLoader = Arc::new(move || {
        loads.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(CountingScorer {
            computed: computed.clone(),
            delay,
        }) as Box<dyn PairScorer>)
    });
    OnnxReranker::with_loader(
        RerankFingerprint {
            backend: "onnx",
            model: "fake".to_string(),
            revision: "0".to_string(),
        },
        loader,
    )
}

fn wait_until_ready(backend: &OnnxReranker) {
    let docs = [RerankDoc { text: "x" }];
    for _ in 0..200 {
        match backend.score("q", &docs, Instant::now() + Duration::from_secs(2)) {
            Err(RerankError::Unavailable(reason)) if reason == "model loading" => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => return,
        }
    }
    panic!("the fake model never became ready");
}

#[test]
fn onnx_first_use_starts_loading_off_the_request_and_skips() {
    let loads = Arc::new(AtomicUsize::new(0));
    let computed = Arc::new(AtomicUsize::new(0));
    let backend = fake_onnx(Duration::ZERO, loads.clone(), computed.clone());
    let docs = [RerankDoc { text: "ab" }];
    let started = Instant::now();
    let first = backend.score("q", &docs, Instant::now() + Duration::from_secs(5));
    assert_eq!(
        first,
        Err(RerankError::Unavailable("model loading".to_string()))
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    wait_until_ready(&backend);
    assert_eq!(
        backend.score("q", &docs, Instant::now() + Duration::from_secs(5)),
        Ok(vec![2.0])
    );
    assert_eq!(loads.load(Ordering::SeqCst), 1);
}

#[test]
fn onnx_worker_drops_a_request_whose_deadline_passed_and_refuses_while_busy() {
    let computed = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    struct GatedScorer {
        computed: Arc<AtomicUsize>,
        entered: crossbeam_channel::Sender<()>,
        release: crossbeam_channel::Receiver<()>,
    }
    impl PairScorer for GatedScorer {
        fn score_pairs(
            &mut self,
            query: &str,
            docs: &[String],
            _deadline: Instant,
        ) -> Result<Vec<f32>, RerankError> {
            self.computed.fetch_add(1, Ordering::SeqCst);
            if query == "held" {
                self.entered.send(()).unwrap();
                self.release.recv().unwrap();
            }
            Ok(docs.iter().map(|doc| doc.len() as f32).collect())
        }
    }
    let scorer_count = computed.clone();
    let loader: ScorerLoader = Arc::new(move || {
        Ok(Box::new(GatedScorer {
            computed: scorer_count.clone(),
            entered: entered_tx.clone(),
            release: release_rx.clone(),
        }) as Box<dyn PairScorer>)
    });
    let backend = OnnxReranker::with_loader(
        RerankFingerprint {
            backend: "onnx",
            model: "gated".into(),
            revision: "0".into(),
        },
        loader,
    );
    wait_until_ready(&backend);
    let baseline = computed.load(Ordering::SeqCst);
    let docs = [RerankDoc { text: "abc" }];

    // A slow job occupies the worker; a second request is refused as busy
    // instead of queuing behind it.
    let deadline = Instant::now() + Duration::from_secs(30);
    let slow = backend.enqueue("held", &docs, deadline).unwrap();
    entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(
        backend.score("q", &docs, Instant::now() + Duration::from_secs(5)),
        Err(RerankError::Unavailable("busy".to_string()))
    );
    // The caller of the slow job gave up at its deadline.
    assert_eq!(
        OnnxReranker::wait_for_reply(&slow, deadline, deadline),
        Err(RerankError::Timeout)
    );
    release_tx.send(()).unwrap();
    // The worker clears busy before sending the reply, even after the caller
    // has timed out. Receiving it is an idle handshake, not a timing guess.
    assert_eq!(
        slow.recv_timeout(Duration::from_secs(30)).unwrap(),
        Ok(vec![3.0])
    );

    // A request whose deadline has already passed when the worker receives it
    // is dropped without inference.
    let computed_before = computed.load(Ordering::SeqCst);
    let expired = backend.enqueue("q", &docs, Instant::now()).unwrap();
    assert_eq!(
        expired.recv_timeout(Duration::from_secs(30)).unwrap(),
        Err(RerankError::Timeout)
    );
    assert_eq!(computed.load(Ordering::SeqCst), computed_before);
    assert!(computed_before > baseline);
}

/// Provisions the pinned gte-reranker-modernbert-base into the model cache
/// named by `AFT_RERANK_ONNX_TEST_CACHE_DIR` (downloading the pinned commit and
/// verifying every file hash when it is not already there), loads it, scores
/// 20 query/document pairs and prints the latency. Runs only when the variable
/// is set (it needs the network or a populated cache); otherwise it returns
/// without loading anything.
#[test]
fn real_onnx_model_scores_twenty_pairs_when_available() {
    let Some(cache_dir) = std::env::var_os("AFT_RERANK_ONNX_TEST_CACHE_DIR").map(PathBuf::from)
    else {
        eprintln!("skipped: AFT_RERANK_ONNX_TEST_CACHE_DIR is not set");
        return;
    };
    let model = onnx::find_allowed_model("gte-reranker-modernbert-base").unwrap();
    let started = Instant::now();
    let files = onnx::provision_model_files_in(model, &cache_dir).expect("provision pinned model");
    eprintln!(
        "provisioned {}@{} in {} ms",
        model.repo(),
        model.commit(),
        started.elapsed().as_millis()
    );
    assert!(onnx::model_file(&files).starts_with(onnx::pinned_snapshot_dir(&cache_dir, model)));
    let threads = onnx::rerank_intra_threads();
    let mut scorer =
        onnx::OnnxPairScorer::load(model.name(), &files, threads).expect("load test model");
    let query = "where is the session cache invalidated";
    let mut docs = (0..19)
        .map(|index| {
            format!(
                "src/render/widget_{index}.rs\npub fn draw_widget_{index}(frame: &mut Frame) {{\n    frame.fill(Color::rgb({index}, 0, 0));\n    frame.stroke_border();\n}}"
            )
        })
        .collect::<Vec<_>>();
    docs.push(
        "src/session/cache.rs\npub fn invalidate(&mut self, id: SessionId) {\n    // Drop the cached session so the next lookup reloads it.\n    self.entries.remove(&id);\n}"
            .to_string(),
    );
    // Run once untimed (the first run allocates buffers), then time a second.
    scorer
        .score_pairs(query, &docs, Instant::now() + Duration::from_secs(60))
        .unwrap();
    let started = Instant::now();
    let scores = scorer
        .score_pairs(query, &docs, Instant::now() + Duration::from_secs(60))
        .unwrap();
    let elapsed = started.elapsed();
    eprintln!(
        "real rerank model: 20 pairs in {} ms with {threads} intra-op threads",
        elapsed.as_millis()
    );
    assert_eq!(scores.len(), 20);
    let best = scores
        .iter()
        .enumerate()
        .max_by(|left, right| left.1.total_cmp(right.1))
        .unwrap()
        .0;
    assert_eq!(
        best, 19,
        "the session-cache document should score highest: {scores:?}"
    );

    // Twenty candidates filled to the candidate-text byte budget, the longest
    // text the engine builds.
    let long_docs = (0..20)
        .map(|index| {
            let mut doc = format!("src/module_{index}.rs\n");
            while doc.len() < CANDIDATE_TEXT_BUDGET_BYTES - 40 {
                doc.push_str(&format!(
                    "    let value_{index} = compute(state, {index});\n"
                ));
            }
            doc
        })
        .collect::<Vec<_>>();
    let started = Instant::now();
    let scores = scorer
        .score_pairs(query, &long_docs, Instant::now() + Duration::from_secs(60))
        .unwrap();
    eprintln!(
        "real rerank model: 20 budget-sized pairs in {} ms",
        started.elapsed().as_millis()
    );
    assert_eq!(scores.len(), 20);
}

/// CPU time this process has used, user plus system, in seconds.
#[cfg(unix)]
fn process_cpu_seconds() -> f64 {
    // SAFETY: getrusage only writes the struct it is given.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    seconds(usage.ru_utime) + seconds(usage.ru_stime)
}

/// Resident memory of this process in MB, as `ps` reports it.
#[cfg(unix)]
fn process_rss_mb() -> f64 {
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<f64>()
        .unwrap_or(0.0)
        / 1024.0
}

/// Cost profile of the local ONNX reranker on realistic candidates: the
/// engine's own candidate texts for source files of this crate, scored for a
/// series of distinct queries the way consecutive searches would be. Prints
/// token lengths, attention batches, and per-call wall time, CPU time and
/// resident memory. Runs only when `AFT_RERANK_ONNX_TEST_CACHE_DIR` names a
/// cache holding the pinned gte-reranker-modernbert-base. The session options
/// can be varied with `AFT_RERANK_PROFILE_SPINNING`,
/// `AFT_RERANK_PROFILE_MEMORY_PATTERN`, `AFT_RERANK_PROFILE_CPU_ARENA` and
/// `AFT_RERANK_PROFILE_ARENA_SHRINKAGE` (`0` or `1`) and
/// `AFT_RERANK_PROFILE_ATTENTION_UNITS`, the thread count with
/// `AFT_RERANK_PROFILE_THREADS`, and the candidate count and text budget with
/// `AFT_RERANK_PROFILE_DOCS` and `AFT_RERANK_PROFILE_BYTES`.
#[cfg(unix)]
#[test]
fn onnx_cost_profile_when_available() {
    use super::super::evidence_descriptor::EvidenceDescriptor;

    let Some(cache_dir) = std::env::var_os("AFT_RERANK_ONNX_TEST_CACHE_DIR").map(PathBuf::from)
    else {
        eprintln!("skipped: AFT_RERANK_ONNX_TEST_CACHE_DIR is not set");
        return;
    };
    let flag =
        |name: &str, default: bool| std::env::var(name).map_or(default, |value| value != "0");
    let number = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let defaults = onnx::SessionTuning::default();
    let tuning = onnx::profiling_tuning(
        defaults,
        flag(
            "AFT_RERANK_PROFILE_SPINNING",
            onnx::intra_op_spinning(&defaults),
        ),
        flag(
            "AFT_RERANK_PROFILE_MEMORY_PATTERN",
            onnx::memory_pattern(&defaults),
        ),
        flag("AFT_RERANK_PROFILE_CPU_ARENA", onnx::cpu_arena(&defaults)),
        flag(
            "AFT_RERANK_PROFILE_ARENA_SHRINKAGE",
            onnx::arena_shrinkage(&defaults),
        ),
        number(
            "AFT_RERANK_PROFILE_ATTENTION_UNITS",
            onnx::attention_units(&defaults),
        ),
    );
    let doc_count = number("AFT_RERANK_PROFILE_DOCS", DEFAULT_TOP_N);
    let byte_budget = number("AFT_RERANK_PROFILE_BYTES", CANDIDATE_TEXT_BUDGET_BYTES);
    let threads = number("AFT_RERANK_PROFILE_THREADS", onnx::rerank_intra_threads());

    let model = onnx::find_allowed_model("gte-reranker-modernbert-base").unwrap();
    let files = onnx::provision_model_files_in(model, &cache_dir).expect("provision pinned model");
    let rss_before_load = process_rss_mb();
    let mut scorer = onnx::OnnxPairScorer::load_with(model.name(), &files, threads, tuning)
        .expect("load test model");
    let rss_loaded = process_rss_mb();

    let root = Path::new(crate::test_support::manifest_dir());
    let mut sources = std::fs::read_dir(root.join("src"))
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|extension| extension == "rs"))
        .collect::<Vec<_>>();
    sources.sort();
    let queries = [
        "where is the session cache invalidated after a config change",
        "how are background bash tasks restored after restart",
        "how does the semantic index persist across configure runs",
        "where are lsp diagnostics polled for server responses",
        "how are imports organized after edits",
        "which code writes the backup before an edit is applied",
        "how does the watcher invalidate stale files",
        "where is the search result page cut and paged",
        "how are tool call timeouts reported to the agent",
        "where is the project root resolved from the request path",
        "how is the callgraph store refreshed after a file change",
        "where are outline symbols extracted from tree-sitter",
    ];
    eprintln!(
        "profile: threads={threads} {tuning:?} docs={doc_count} bytes={byte_budget} rss_before_load_mb={rss_before_load:.0} rss_loaded_mb={rss_loaded:.0}"
    );
    for (index, query) in queries.iter().enumerate() {
        // A sliding window over the files, so consecutive calls see
        // different texts and lengths, as consecutive searches do.
        let docs = (0..doc_count)
            .map(|offset| {
                let path = sources[(index * 7 + offset) % sources.len()].clone();
                let result = CandidateResult::new_exact(
                    path,
                    None,
                    EvidenceDescriptor::for_e1(1, true, false),
                );
                let mut text = candidate_text(root, &result, query);
                let mut cut = byte_budget.min(text.len());
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                text.truncate(cut);
                text
            })
            .collect::<Vec<_>>();
        let lengths = scorer.pair_token_lengths(query, &docs).unwrap();
        let batches = onnx::attention_batches_for_lengths(&lengths, onnx::attention_units(&tuning));
        let cpu = process_cpu_seconds();
        let started = Instant::now();
        scorer
            .score_pairs(query, &docs, Instant::now() + Duration::from_secs(120))
            .unwrap();
        let wall = started.elapsed().as_secs_f64();
        let cpu = process_cpu_seconds() - cpu;
        eprintln!(
            "call={index:02} tokens_total={} tokens_max={} batches={:?} wall_s={wall:.3} cpu_s={cpu:.3} rss_mb={:.0}",
            lengths.iter().sum::<usize>(),
            lengths.iter().max().unwrap(),
            batches.iter().map(|range| range.len()).collect::<Vec<_>>(),
            process_rss_mb()
        );
    }
}
#[test]
fn remote_slot_factory_installs_ready_and_reports_bad_configuration() {
    let (endpoint, server) = remote::serve(r#"[{"index":0,"score":0.7}]"#, 200, Duration::ZERO);
    let inputs = slot::BuildInputs::new_for_test(
        SearchConfig {
            rerank: Some(RerankConfig {
                backend: Some(RerankBackendKind::Remote),
                model: Some("served-model".into()),
                endpoint: Some(format!("tei+{endpoint}")),
                ..Default::default()
            }),
        },
        Default::default(),
        false,
        false,
        None,
        0,
    );
    let slot = slot::BackendSlot::default();
    slot.reconcile(inputs.clone());
    wait_for(|| is_ready(&slot.read(inputs.clone())));
    let slot::Installed::Ready(selected) = slot.read(inputs.clone()) else {
        panic!("remote build was not installed")
    };
    assert!(!selected.fail_closed);
    assert_eq!(selected.backend.max_batch(), 20);
    assert_eq!(selected.backend.fingerprint().model, "served-model");
    assert_eq!(
        selected
            .backend
            .score(
                "q",
                &[RerankDoc { text: "a" }],
                Instant::now() + Duration::from_secs(2)
            )
            .unwrap(),
        vec![0.7]
    );
    assert_eq!(
        server.join().unwrap(),
        serde_json::json!({"query":"q","texts":["a"]})
    );
    let mut invalid = inputs;
    bridge::search_mut(&mut invalid)
        .rerank
        .as_mut()
        .unwrap()
        .endpoint = Some("file:///tmp/model".into());
    slot.reconcile(invalid.clone());
    wait_for(
        || matches!(slot.read(invalid.clone()), slot::Installed::NotReady(reason) if reason.contains("HTTP(S) base URL")),
    );
    // Turn reranking off after checking the failure reason, so retries for this
    // invalid endpoint cannot install a backend in the test's slot.
    let mut off = invalid;
    bridge::search_mut(&mut off).rerank = None;
    slot.reconcile(off);
}

#[test]
fn synapse_slot_factory_installs_pinned_ready_and_reports_failed_discovery() {
    let (_directory, path, server) = synapse::fake_daemon(
        vec![
            Some(
                serde_json::json!({"result":{"models":[{"model_id":"reranker","fingerprints":["fp-slot"]}]}}),
            ),
            Some(serde_json::json!({"result":{"fingerprint":"fp-slot","scores":[3.0]}})),
        ],
        true,
    );
    let inputs = slot::BuildInputs::new_for_test(
        SearchConfig {
            rerank: Some(RerankConfig {
                backend: Some(RerankBackendKind::Synapse),
                model: Some("reranker".into()),
                ..Default::default()
            }),
        },
        synapse::config(path),
        true,
        false,
        None,
        0,
    );
    let slot = slot::BackendSlot::default();
    slot.reconcile(inputs.clone());
    wait_for(|| match slot.read(inputs.clone()) {
        slot::Installed::Ready(_) => true,
        slot::Installed::NotReady(reason) => reason != "backend not ready",
        slot::Installed::Off => false,
    });
    let slot::Installed::Ready(selected) = slot.read(inputs.clone()) else {
        panic!("Synapse build was not installed")
    };
    assert!(!selected.fail_closed);
    assert_eq!(selected.backend.fingerprint().revision, "fp-slot");
    assert_eq!(
        selected
            .backend
            .score(
                "q",
                &[RerankDoc { text: "a" }],
                Instant::now() + Duration::from_secs(2)
            )
            .unwrap(),
        vec![3.0]
    );
    let requests = server.join().unwrap();
    assert_eq!(requests[0]["method"], "models.list");
    assert_eq!(requests[1]["params"]["required_fingerprint"], "fp-slot");
    let (_directory, path, server) = synapse::fake_daemon(
        vec![Some(serde_json::json!({"result":{"models":[]}}))],
        true,
    );
    let mut invalid = inputs;
    *bridge::semantic_mut(&mut invalid) = synapse::config(path);
    slot.reconcile(invalid.clone());
    wait_for(
        || matches!(slot.read(invalid.clone()), slot::Installed::NotReady(reason) if reason.contains("does not serve reranker")),
    );
    assert_eq!(server.join().unwrap().len(), 1);
    let mut off = invalid;
    bridge::search_mut(&mut off).rerank = None;
    slot.reconcile(off);
}

#[test]
fn unregistered_synapse_rerank_keeps_fused_order_promptly() {
    let (_project, ctx) = probe_project(30);
    let fused = stream(&ctx, 100, 30);
    let (_directory, path, server) = synapse::fake_daemon(Vec::new(), false);
    ctx.update_config(|config| {
        config.semantic.subc_connection_file = Some(path);
        config.search.rerank = Some(RerankConfig {
            backend: Some(RerankBackendKind::Synapse),
            timeout_ms: Some(5_000),
            ..Default::default()
        });
    });
    wait_for(
        || matches!(installed_backend(&ctx), slot::Installed::NotReady(reason) if reason.contains("not registered")),
    );
    let started = Instant::now();
    let (first, text) = page(&ctx, 10, 0);
    let elapsed = started.elapsed();
    assert_eq!(first, fused[..10]);
    assert!(text.contains("rerank skipped:"), "{text}");
    assert!(text.contains("not registered"), "{text}");
    assert!(
        elapsed < Duration::from_secs(2),
        "search waited for Synapse: {elapsed:?}"
    );
    assert!(server.join().unwrap().is_empty());
}

#[test]
fn blocked_synapse_connect_never_delays_searches_reading_not_ready() {
    let (_project, ctx) = probe_project(30);
    let fused = stream(&ctx, 100, 30);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (_directory, path, server) = synapse::fake_daemon_gated(
        vec![Some(
            serde_json::json!({"result":{"models":[{"model_id":"reranker","fingerprints":["fp-slot"]}]}}),
        )],
        true,
        Some((entered_tx, release_rx)),
    );
    ctx.update_config(|config| {
        config.semantic = synapse::config(path);
        config.search.rerank = Some(RerankConfig {
            backend: Some(RerankBackendKind::Synapse),
            model: Some("reranker".into()),
            timeout_ms: Some(5000),
            ..Default::default()
        });
    });
    entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let started = Instant::now();
    let (first, text) = page(&ctx, 10, 0);
    let (second, _) = page(&ctx, 10, 10);
    let elapsed = started.elapsed();
    let pending = matches!(installed_backend(&ctx), slot::Installed::NotReady(_));
    release_tx.send(()).unwrap();
    assert!(
        elapsed < Duration::from_secs(1),
        "search waited for Synapse connect: {elapsed:?}"
    );
    assert!(
        pending,
        "search should read NotReady while models.list is blocked"
    );
    assert!(text.contains("rerank skipped: backend not ready"), "{text}");
    assert_eq!(first, fused[..10]);
    assert_eq!(second, fused[10..20]);
    wait_for(|| is_ready(&installed_backend(&ctx)));
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["method"], "models.list");
}

#[test]
fn cache_root_unavailable_reranker_never_activates() {
    let mut inputs = onnx_inputs(None);
    bridge::set_cache_unavailable(&mut inputs, true);
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = Arc::clone(&builds);
    let slot = bridge::slot_with_constructor(Arc::new(move |_| {
        observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(None)
    }));
    assert!(matches!(slot.read(inputs.clone()), slot::Installed::Off));
    assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(bridge::build_backend(&inputs)
        .err()
        .unwrap()
        .contains("cache_dir_unavailable"));
}

#[test]
fn cache_root_onnx_factory_passes_configured_model_cache_to_provisioner() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("volume");
    std::fs::create_dir(&parent).unwrap();
    // Resolve the folder the way prepare does (on Windows, the plain spelling
    // rather than a verbatim `\\?\` path), so the simulated volume and the
    // expected model path name the folder prepare will use.
    let parent = aft_engine::test_bridge::bash_remote::canonical_root_path(&parent).unwrap();
    let model = onnx::ALLOWED_MODELS.last().unwrap().name();
    let mut config = crate::config::Config {
        storage_dir: Some(temp.path().join("storage")),
        cache_dir: Some(parent.clone()),
        ..Default::default()
    };
    config.search.rerank = Some(crate::config::RerankConfig {
        backend: Some(crate::config::RerankBackendKind::Onnx),
        model: Some(model.to_string()),
        ..Default::default()
    });
    assert!(
        aft_engine::test_bridge::display_data::reader_floor::prepare_cache_root_for_test(
            &mut config
        )
        .is_none()
    );
    let inputs = slot::BuildInputs::from_config(&config, false);
    let (result, observed) = onnx::with_provision_probe(model, || bridge::build_backend(&inputs));
    assert!(result.err().unwrap().contains("provision path observed"));
    assert_eq!(observed, vec![parent.join("aft/semantic/models")]);
    assert!(!temp.path().join("storage/semantic").exists());
}

#[test]
fn cache_root_onnx_backends_do_not_share_across_cache_paths() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first-model-cache");
    let second = temp.path().join("second-model-cache");
    let one = onnx::shared_onnx_reranker_in(None, Some(first.clone()), None).unwrap();
    let same = onnx::shared_onnx_reranker_in(None, Some(first.clone()), None).unwrap();
    let other = onnx::shared_onnx_reranker_in(None, Some(second.clone()), None).unwrap();
    assert!(Arc::ptr_eq(&one, &same));
    assert!(!Arc::ptr_eq(&one, &other));
    assert!(!first.exists());
    assert!(!second.exists());
}

/// The reranker's cache lease only proves the cache context is alive. When
/// the cache volume disappears and leaves a writable empty folder at its path,
/// the model download must still refuse rather than recreate the folders
/// and put the model on the main disk.
#[test]
fn cache_root_rerank_model_download_refuses_a_replaced_cache_root() {
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("storage");
    let volume = temp.path().join("cache-volume");
    std::fs::create_dir(&volume).unwrap();
    let mut config = Config {
        storage_dir: Some(storage.clone()),
        cache_dir: Some(volume.clone()),
        ..Default::default()
    };
    let warning = aft_engine::test_bridge::display_data::reader_floor::prepare_cache_root_for_test(
        &mut config,
    );
    assert!(warning.is_none(), "cache root not enrolled: {warning:?}");
    let models = config.semantic.local_cache_dir.clone().unwrap();
    // On Unix the lease stays alive, as it does for a running reranker whose
    // context never retired. Windows cannot remove a folder the lease holds.
    #[cfg(windows)]
    drop(config);
    #[cfg(not(windows))]
    let _live_lease = config;
    std::fs::remove_dir_all(&volume).unwrap();
    std::fs::create_dir(&volume).unwrap();

    let model = onnx::find_allowed_model(onnx::DEFAULT_MODEL).unwrap();
    let error = onnx::provision_model_files_in(model, &models).unwrap_err();

    assert!(
        error.starts_with(crate::root_cache::CACHE_DIR_UNAVAILABLE),
        "{error}"
    );
    assert_eq!(
        std::fs::read_dir(&volume).unwrap().count(),
        0,
        "the download recreated folders on the replacement volume"
    );
    assert!(!storage.join("semantic").exists());
}

/// Records the candidate texts it is asked to score, and refuses to score
/// once file text may not be sent, as the backends that send it do.
struct RecordingBackend {
    texts: Mutex<Vec<String>>,
    /// Run after the candidates are chosen and before they are scored.
    before_score: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl RerankBackend for RecordingBackend {
    fn fingerprint(&self) -> RerankFingerprint {
        RerankFingerprint {
            backend: "recording",
            model: "recording".to_string(),
            revision: "1".to_string(),
        }
    }

    fn max_batch(&self) -> usize {
        if let Some(run) = self.before_score.lock().unwrap().take() {
            run();
        }
        usize::MAX
    }

    fn score(
        &self,
        _query: &str,
        docs: &[RerankDoc<'_>],
        _deadline: Instant,
    ) -> Result<Vec<f32>, RerankError> {
        if !read_deny::may_send() {
            return Err(RerankError::Unavailable(read_deny::NOT_SENT.into()));
        }
        let mut texts = self.texts.lock().unwrap();
        texts.extend(docs.iter().map(|doc| doc.text.to_string()));
        Ok(docs.iter().map(|doc| file_number(doc.text)).collect())
    }
}

#[test]
fn a_denied_file_is_never_sent_to_be_reranked() {
    let (project, ctx) = probe_project(12);
    let ctx = Arc::new(ctx);
    let backend = Arc::new(RecordingBackend {
        texts: Mutex::default(),
        before_score: Mutex::default(),
    });
    let sent = |needle: &str| {
        let texts = backend.texts.lock().unwrap();
        texts.iter().filter(|text| text.contains(needle)).count()
    };
    let denied = project.path().join("src/file_07.rs");
    with_backend(backend.clone(), false, || {
        let (files, _) = page(&ctx, 20, 0);
        assert!(files.contains(&"file_07.rs".to_string()), "{files:?}");
        assert_eq!(sent("file_07.rs"), 1, "the control sends the file");

        ctx.update_config(|config| config.sandbox.read_deny = vec![denied]);
        let (files, _) = page(&ctx, 20, 0);
        assert_eq!(files.len(), 11, "{files:?}");
        assert_eq!(sent("file_06.rs"), 2, "the allowed files are reranked");
        assert_eq!(sent("file_07.rs"), 1);

        // The setting changes after this search chose its candidates.
        let (other, changing) = (project.path().join("src/file_03.rs"), Arc::clone(&ctx));
        *backend.before_score.lock().unwrap() = Some(Box::new(move || {
            changing.update_config(|config| config.sandbox.read_deny = vec![other]);
        }));
        let (_, text) = page_for(&ctx, "where is each rerank probe token handled", 20, 0);
        assert!(
            text.contains("rerank skipped: candidate source incomplete"),
            "{text}"
        );
        assert_eq!(sent("file_03.rs"), 2, "nothing was sent after the change");
        // The skip isn't kept: the next search reranks what is allowed now.
        page_for(&ctx, "where is each rerank probe token handled", 20, 0);
        assert_eq!(sent("file_03.rs"), 2);
        assert_eq!(sent("file_07.rs"), 2);
    });
}

#[test]
fn personal_read_rules_leave_closed_text_out_of_ranking_requests() {
    use aft_base::read_deny::{ReadDeny, RuleFilter};
    use aft_base::read_rules::RuleList;

    let (project, ctx) = probe_project(12);
    let root = project.path().canonicalize().unwrap();
    let encoded = serde_json::value::RawValue::from_string(
        r#"{"version":1,"rules":[{"resource":"src/file_07.rs","effect":"deny"}]}"#.into(),
    )
    .unwrap();
    let RuleList::Known(compiled) = RuleList::parse(&encoded).unwrap() else {
        unreachable!()
    };
    let rules = RuleFilter::new(compiled, &root, &root, false);
    let backend = Arc::new(RecordingBackend {
        texts: Mutex::default(),
        before_score: Mutex::default(),
    });
    with_backend(backend.clone(), false, || {
        let (files, _) = page(&ctx, 20, 0);
        assert!(files.iter().any(|file| file == "file_07.rs"));
        assert!(backend
            .texts
            .lock()
            .unwrap()
            .iter()
            .any(|text| text.contains("file_07.rs")));
        backend.texts.lock().unwrap().clear();

        let _rules = aft_db::read_fence::carry_read_deny(Some(ReadDeny::with_rule_filter(
            &[],
            &root,
            rules.clone(),
        )));
        let (files, _) = page(&ctx, 20, 0);
        assert!(!files.iter().any(|file| file == "file_07.rs"), "{files:?}");
        let texts = backend.texts.lock().unwrap();
        assert!(texts.iter().any(|text| text.contains("file_06.rs")));
        assert!(texts.iter().all(|text| !text.contains("file_07.rs")));
        assert_eq!(rules.counts(), (1, 0));
    });
}
