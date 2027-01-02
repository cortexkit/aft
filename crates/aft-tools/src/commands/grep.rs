use std::collections::{HashMap, HashSet};

pub(crate) mod capture;
pub(super) mod documents;
mod path_patterns;
use std::path::{Path, PathBuf};

use crate::commands::semantic_search::snippet_bounds::RenderedWindow;
use crate::context::AppContext;
use crate::file_kind::{ContentKind, FileKind, FileKindCache};
use crate::grep_executor::{
    self, parse_path_glob_list, plural, split_brace_aware, walk_coverage_note, GrepParams,
};
use crate::pattern_compile::CompileOpts;
#[cfg(test)]
use crate::pattern_compile::{self, CompileResult};
use crate::protocol::{RawRequest, Response};
use crate::search_index::{
    build_path_filters, GrepMatch, GrepResult, GrepScanOrder, IndexStatus, WalkBound,
};
use aft_index::agent_pattern::{
    compile_agent_pattern, AgentPattern, PatternRefusal, PatternRepair,
};

pub(crate) use crate::grep_executor::ripgrep_glob;
pub(crate) use crate::search_index::{GREP_LINE_TRUNCATED_MARKER, GREP_MAX_LINE_CHARS};

/// Matching lines the grep tool shows on a page after the first unless the
/// caller asks for a different page size through `max_results`.
const DEFAULT_MAX_RESULTS: usize = 100;
const MAX_GREP_OFFSET: usize = 100000;
const MAX_LINE_CHARS: usize = 200;
const MAX_MATCHES_PER_FILE: usize = 10;
const MAX_DISPLAY_MATCHES_PER_FILE: usize = 5;
/// Byte budget for the match rows of one grep reply (file headers included).
/// Rows past the budget are left for the next page instead of being printed.
pub(crate) const GREP_MAX_OUTPUT_BYTES: usize = crate::tool_output::LIST_BODY_BYTES;

#[cfg(test)]
mod contract_tests {
    use super::*;

    #[test]
    fn grep_rejects_excessive_offset_before_pattern_compile() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        );
        for offset in [100001, u64::MAX] {
            let req = serde_json::from_value(serde_json::json!({"id": "offset", "command": "grep", "pattern": r"\q", "offset": offset})).unwrap();
            let response = handle_grep(&req, &ctx);
            assert_eq!(
                response.data["code"], "invalid_request",
                "{:?}",
                response.data
            );
        }
        for offset in [0, 100000] {
            let req = serde_json::from_value(serde_json::json!({"id": "offset", "command": "grep", "pattern": r"\q", "offset": offset})).unwrap();
            assert_eq!(handle_grep(&req, &ctx).data["code"], "invalid_pattern");
        }
    }
}

/// Matching lines the engine keeps for one request: every row the offset
/// limit can reach, plus one page.
pub(super) fn store_cap(project_root: &Path, page_size: usize) -> usize {
    #[cfg(test)]
    if let Some(cap) = work_probe::store_cap(project_root) {
        return cap;
    }
    #[cfg(not(test))]
    let _ = project_root;
    MAX_GREP_OFFSET.saturating_add(page_size)
}

/// Test-only counters and overrides for the page layout: they let tests
/// prove that its work grows with the rows involved, not with file sizes or
/// with the number of files times the deepest file, and shrink the store cap
/// so a capped search needs only a small fixture.
#[cfg(test)]
pub(crate) mod work_probe {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    thread_local! {
        /// Slots `round_robin_order` examined on this thread.
        pub(crate) static ROUND_ROBIN_VISITS: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn visit_round_robin_slot() {
        ROUND_ROBIN_VISITS.with(|visits| visits.set(visits.get() + 1));
    }

    static STORE_CAPS: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();

    /// Reads of a file to window its long lines, and passes over its bytes
    /// to find the requested lines.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct FileWork {
        pub reads: usize,
        pub line_scans: usize,
    }

    static FILE_WORK: OnceLock<Mutex<HashMap<PathBuf, FileWork>>> = OnceLock::new();

    pub(crate) fn record(path: &Path, update: impl FnOnce(&mut FileWork)) {
        if let Ok(mut work) = FILE_WORK.get_or_init(Default::default).lock() {
            update(work.entry(path.to_path_buf()).or_default());
        }
    }

    pub(crate) fn file_work(path: &Path) -> FileWork {
        FILE_WORK
            .get_or_init(Default::default)
            .lock()
            .map(|work| work.get(path).copied().unwrap_or_default())
            .unwrap_or_default()
    }

    /// Store cap for searches whose project root is `root`.
    pub(crate) fn set_store_cap(root: &Path, cap: usize) {
        if let Ok(mut caps) = STORE_CAPS.get_or_init(Default::default).lock() {
            caps.insert(root.to_path_buf(), cap);
        }
    }

    pub(crate) fn store_cap(root: &Path) -> Option<usize> {
        STORE_CAPS
            .get_or_init(Default::default)
            .lock()
            .ok()
            .and_then(|caps| caps.get(root).copied())
    }
}

pub fn handle_grep(req: &RawRequest, ctx: &AppContext) -> Response {
    let config = ctx.config();
    let _pin = false.then(|| ctx.pin_config_to(config));
    let response = ctx.with_read_policy_snapshot(&req.id, || {
        crate::bounded_io::with_skip_disclosure(|| {
            crate::context::confinement::with_floor_disclosure(|| {
                crate::bounded_io_command::command(req, ctx, handle_grep_inner)
            })
        })
    });
    if let Some(slot) = crate::capture::current() {
        slot.finish_grep_output(&response);
    }
    response
}

#[cfg(test)]
thread_local! {
    static AFTER_SEARCH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod deadline_tests;

fn handle_grep_inner(req: &RawRequest, ctx: &AppContext) -> Response {
    let pattern = match req.params.get("pattern").and_then(|value| value.as_str()) {
        Some(pattern) => pattern,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "grep: missing required param 'pattern'",
            );
        }
    };

    let case_sensitive = req
        .params
        .get("case_sensitive")
        .and_then(|value| value.as_bool())
        .unwrap_or(true);
    // `max_results`, when set, is the page size; `offset` skips that many
    // printed rows of the ordered result.
    let explicit_page_rows = req
        .params
        .get("max_results")
        .and_then(|value| value.as_u64())
        .map(|value| value as usize)
        .filter(|value| *value > 0);
    let page_size = explicit_page_rows.unwrap_or(DEFAULT_MAX_RESULTS);
    let offset = req
        .params
        .get("offset")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    if offset > MAX_GREP_OFFSET as u64 {
        return Response::error(
            &req.id,
            "invalid_request",
            "grep: 'offset' must be at most 100000",
        );
    }
    let offset = offset as usize;
    // The engine counts and keeps every match up to this store cap, so totals
    // are exact and pages are cut from one fully sorted list. The cap keeps
    // memory bounded for a pattern that matches nearly every line; it covers
    // the last page the offset limit can reach, and a search that passes it
    // reports its total as a lower bound.
    let max_results = store_cap(&grep_executor::project_root(ctx), page_size);

    let AgentPattern { compiled, repair } = match compile_agent_pattern(
        pattern,
        CompileOpts {
            case_insensitive: !case_sensitive,
            ..CompileOpts::default()
        },
    ) {
        Ok(pattern) => pattern,
        Err(PatternRefusal::Invalid(message)) => {
            return Response::error_with_data(
                &req.id,
                "invalid_pattern",
                message,
                serde_json::json!({"pattern": pattern}),
            );
        }
        Err(PatternRefusal::Unsupported(feature)) => {
            return Response::error_with_data(
                &req.id,
                "invalid_pattern",
                format!("AFT's search doesn't support {feature}. Rewrite the pattern without it."),
                serde_json::json!({"pattern": pattern, "feature": feature}),
            );
        }
    };

    let path_filters = || {
        let (include, mut exclude) =
            parse_path_glob_list(raw_string_param(&req.params, "include"))?;
        exclude.extend(string_array_param(&req.params, "exclude"));
        let filters = build_path_filters(&include, &exclude)?;
        Ok::<_, String>((include, exclude, filters))
    };
    let (include, exclude, filters) = match path_filters() {
        Ok(parsed) => parsed,
        Err(error) => {
            return Response::error(
                &req.id,
                "invalid_request",
                format!("grep: invalid include/exclude glob: {}", error),
            );
        }
    };

    // One file with the whole text of a cut tool result. The search then takes
    // its resolved path, the only one that this call may open.
    let mut saved_output = None;
    if let Some(path) = saved_output_candidate(&req.params) {
        match ctx.open_saved_output(&req.id, Path::new(path)) {
            Some(Ok(saved)) => saved_output = Some(saved),
            Some(Err(refusal)) => return refusal,
            None => {}
        }
    }
    let saved_path = saved_output
        .as_ref()
        .map(|saved| serde_json::json!(saved.path()));

    let (mut scope, missing_roots) = match grep_executor::resolve_partial_grep_scope(
        ctx,
        saved_path.as_ref().or_else(|| req.params.get("path")),
        max_results,
        &req.id,
        req.session(),
        &ctx.search_read_policy(crate::context::WorkerSearchTool::Grep),
        &|path| held_text_source(req, ctx, path),
    ) {
        Ok(scope) => scope,
        Err(response) if saved_output.is_some() && response.data["code"] == "path_not_found" => {
            return crate::context::OpenSavedOutput::gone(&req.id);
        }
        Err(response) => return response,
    };
    let project_root = grep_executor::project_root(ctx);
    let filters = match path_patterns::narrow(&req.params, &scope, filters) {
        Ok(filters) => filters,
        Err(error) => {
            return Response::error(
                &req.id,
                "invalid_request",
                format!("grep: invalid path pattern: {error}"),
            );
        }
    };
    let explicitly_named = if !req.params["path"].is_null() {
        scope
            .roots
            .iter()
            .map(|root| root.search_root.clone())
            .collect()
    } else {
        Vec::new()
    };
    crate::context::confinement::set_floor_name_filter(&project_root, &filters, explicitly_named);
    // Search roots that are files: naming a file as `path` prints its lines
    // whatever kind of file it is.
    let file_roots: Vec<PathBuf> = scope
        .roots
        .iter()
        .filter(|root| crate::bounded_io::metadata(&root.search_root).is_ok_and(|m| m.is_file()))
        .map(|root| root.search_root.clone())
        .collect();
    let total_started = std::time::Instant::now();
    let ignored_probe = file_roots
        .is_empty()
        .then(|| grep_executor::start_scope_ignored_probe(&scope))
        .flatten();
    let search_start = std::time::Instant::now();
    let params = GrepParams {
        include,
        exclude,
        max_results,
        path_exclusion: crate::project_content::closes_cortexkit_data()
            .then_some(closed_cortexkit_data_path),
    };
    let document_enabled = documents::enabled();
    let named_formats = document_enabled
        .then(|| documents::include_formats(&params.include))
        .unwrap_or_default();
    let pictures = documents::picture_selection(req, &scope, &params.include);
    let document_deadline = super::document::deadline();
    let mut document_result = document_enabled
        .then(|| {
            grep_executor::documents::search(
                ctx,
                &mut scope,
                &project_root,
                &filters,
                &params,
                &file_roots,
                &named_formats,
                &pictures,
                &compiled,
                document_deadline,
                documents::stamp_path,
                documents::stamp,
                documents::read_with_batch,
            )
        })
        .flatten();
    let document_filters = document_result
        .as_ref()
        .filter(|result| !result.report.handled_paths.is_empty())
        .map(|result| {
            filters
                .clone()
                .without_files(result.report.handled_paths.iter().cloned())
        });
    let search_filters = document_filters.as_ref().unwrap_or(&filters);
    let single_file_checkout_status = scope
        .explicit_single_file
        .then(|| checkout_status_for_named_file(ctx, &scope));
    // Past the store cap, which lines are kept must not depend on how
    // parallel workers are scheduled, or two requests over unchanged files
    // could store different lines and their pages would overlap or skip rows.
    // A path-ordered scan keeps the first lines by path and line in one
    // parallel pass (see `GrepScanOrder::Path`).
    let order = GrepScanOrder::Path;
    // A parent folder session answers from its child repositories' indexes.
    // Child indexes intentionally omit ignored targets, just like the local
    // index. An explicitly named ignored root must use the direct walk instead,
    // and so must a call whose places all lie outside the repositories.
    let parent_answer = if crate::context::confinement::active()
        || scope.roots.iter().any(|root| root.ignored_target)
        || missing_roots.is_empty()
            && crate::parent_search::outside_every_repository(
                ctx,
                scope.roots.iter().map(|root| root.search_root.as_path()),
            ) {
        None
    } else {
        crate::parent_search::grep_fan_out(ctx, &compiled, &scope, &params, search_filters, order)
    };
    let (mut result, phases, parent_gaps) = match parent_answer {
        Some(answer) => answer,
        None => {
            let (result, phases) = grep_executor::execute_profiled_with_filters_in_order(
                ctx,
                &compiled,
                &scope,
                &params,
                search_filters,
                order,
            );
            (result, phases, Vec::new())
        }
    };
    if result.index_sources_unavailable {
        return crate::context::view_load_error_response(
            &req.id,
            result.index_read_gaps.join("; "),
        );
    }
    let documents_in_scope = document_result
        .as_ref()
        .is_some_and(|documents| !documents.report.handled_paths.is_empty());
    let text_before_documents = document_result
        .as_ref()
        .is_some_and(|documents| documents.has_deferred_matches())
        .then(|| result.clone());
    if let Some(documents) = document_result.as_mut() {
        result = documents.merge(result, &project_root, max_results);
    }
    let mut search_ms = search_start.elapsed().as_secs_f64() * 1000.0;
    let ignored_scope = ignored_probe.and_then(grep_executor::IgnoredScopeProbe::finish);
    #[cfg(test)]
    AFTER_SEARCH.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    if file_roots.len() < scope.roots.len() {
        grep_executor::preserve_walk_at_read_deadline(&mut result, false);
    }
    let scope_probe_started = std::time::Instant::now();
    let walk_incomplete = result.walk_truncated
        || result.skipped_foreign_mounts > 0
        || !result.index_read_gaps.is_empty();
    let scan_incomplete = result.scan_deadline_reached;
    if walk_incomplete || scan_incomplete {
        crate::context::confinement::note_incomplete_floor_walk();
    }
    let scope_presence = documents_in_scope
        .then_some(true)
        .or(phases.indexed_scope_has_files)
        .or_else(|| {
            phases.walk_counts.and_then(|counts| {
                (counts.eligible > 0 || !walk_incomplete).then_some(counts.eligible > 0)
            })
        })
        .or_else(|| {
            // A stopped walk or scan cannot prove absence. Probing again can
            // consume the reply budget and replace the results already found.
            (scan_incomplete && (!file_roots.is_empty() || result.files_searched > 0))
                .then_some(true)
        })
        .or_else(|| {
            (!walk_incomplete && !scan_incomplete)
                .then(|| grep_executor::scope_has_files(&scope, &filters))
                .flatten()
        });
    let scope_has_files = scope_presence != Some(false);
    let empty_counts = if !scope_has_files {
        grep_executor::scope_file_counts(&scope, &filters)
    } else {
        None
    };
    let ignored_scope =
        ignored_scope.filter(|entries| scope_has_files && !entries.names.is_empty());
    let ignored_scope_note = ignored_scope.as_ref().and_then(ignored_scope_note);
    let scope_probe = scope_probe_started.elapsed();
    let format_started = std::time::Instant::now();
    let slot = crate::capture::current();
    let mut captured;
    let page_request = GrepPageRequest {
        project_root: &project_root,
        include: &params.include,
        file_roots: &file_roots,
        single_file_checkout_status,
        offset,
        explicit_page_rows,
        ignored_scope_note: ignored_scope_note.as_deref(),
    };
    let output =
        if let (Some(documents), Some(text)) = (document_result.as_mut(), text_before_documents) {
            let mut check_time = std::time::Duration::ZERO;
            let cache = ctx.cache_dir();
            let scans = aft_documents::SCANS_SUPPORTED && ctx.config().documents_scans;
            let checked_layout = loop {
                // The draft stays private, including a capture made for it. Keep
                // the very same layout after validation so a second layout cannot
                // introduce unchecked names from a changing ordinary-text result.
                captured = slot
                    .as_ref()
                    .map(|slot| capture::Page::new(slot.detail_limit()));
                let draft = render_grep_page(&result, &page_request, captured.as_mut());
                let paths = draft
                    .named_files()
                    .filter(|path| documents.needs_check(path))
                    .map(Path::to_path_buf)
                    .collect();
                let started = std::time::Instant::now();
                let changed = documents.check_page(
                    paths,
                    &compiled,
                    max_results,
                    document_deadline,
                    |path| documents::stamp(path, document_deadline),
                    |path| documents::read(path, &cache, document_deadline, scans, None),
                );
                check_time += started.elapsed();
                if !changed {
                    break draft;
                }
                let started = std::time::Instant::now();
                let previous = result;
                result = documents.merge(text.clone(), &project_root, max_results);
                result.scan_deadline_reached |= previous.scan_deadline_reached;
                result.engine_capped |= previous.engine_capped;
                check_time += started.elapsed();
            };
            search_ms += check_time.as_secs_f64() * 1000.0;
            #[cfg(feature = "test-support")]
            if std::env::var_os("AFT_BENCH_DOCUMENT_PHASES").is_some() {
                eprintln!(
                    "document_phase grep_page_check_ms={:.3}",
                    check_time.as_secs_f64() * 1000.0
                );
            }
            checked_layout
        } else {
            captured = slot
                .as_ref()
                .map(|slot| capture::Page::new(slot.detail_limit()));
            render_grep_page(&result, &page_request, captured.as_mut())
        };
    let next_offset = output.next_offset;
    let text = output.text.clone();
    let post_filter_format = phases.query.post_filter + format_started.elapsed();
    crate::slog_debug!(
        "perf grep phases: snapshot_acquire={:.3}ms query_decomposition={:.3}ms trigram_lookup={:.3}ms pread_verify={:.3}ms candidates={} bytes={} post_filter/format={:.3}ms scope_probe={:.3}ms total={:.3}ms",
        phases.snapshot_acquire.as_secs_f64() * 1000.0,
        phases.query_decomposition.as_secs_f64() * 1000.0,
        phases.query.trigram_lookup.as_secs_f64() * 1000.0,
        phases.query.pread_verify.as_secs_f64() * 1000.0,
        phases.query.candidate_count,
        phases.query.bytes_verified,
        post_filter_format.as_secs_f64() * 1000.0,
        scope_probe.as_secs_f64() * 1000.0,
        total_started.elapsed().as_secs_f64() * 1000.0,
    );

    let mut body = serde_json::json!({
        "text": text,
        "complete": missing_roots.is_empty() && scope_presence.is_some() && !result.walk_truncated
            && !result.scan_deadline_reached
            && result.skipped_foreign_mounts == 0
            && result.missing_on_disk == 0
            && result.index_read_gaps.is_empty(),
        "no_files_matched_scope": !scope_has_files,
        "skipped_foreign_mounts": result.skipped_foreign_mounts,
        "matches": output.matches_json(),
        "rendered_matches": output.rendered,
        "offset": offset,
        "output_byte_capped": output.rendered < output.page.len(),
        "lines_truncated": output.lines_truncated,
        "next_offset": next_offset,
        "total_matches": result.total_matches,
        "display_matches": output.display_total,
        "counted_matches": output.counted_matches,
        "counted_files": output.counted_files.iter().map(|(file, lines, kind)| serde_json::json!({
            "file": file,
            "lines": lines,
            "kind": kind.label(),
        })).collect::<Vec<_>>(),
        "files_searched": result.files_searched,
        "files_read_directly": result.files_read_directly,
        "files_with_matches": result.files_with_matches,
        "index_status": result.index_status.as_str(),
        "truncated": result.truncated,
        "search_ms": (search_ms * 1000.0).round() / 1000.0,
    });
    if offset.saturating_add(output.rendered) < output.display_total || output.counted_matches > 0 {
        // `complete` is about the search. A program that reads only that would
        // take the rows of this page for all matches.
        body["matches_complete"] = serde_json::json!(false);
    }
    if let Some(entries) = ignored_scope {
        attach_ignored_entries(&mut body, &entries);
    }
    if let Some(counts) = phases.walk_counts {
        body["entries_examined"] = serde_json::json!(counts.entries_visited);
        body["files_examined"] = serde_json::json!(counts.examined);
    }
    if !result.index_read_gaps.is_empty() {
        body["index_read_gap"] = serde_json::json!(result.index_read_gaps);
        if let Some(text) = body["text"].as_str() {
            body["text"] =
                serde_json::json!(format!("{text}\n\n{}", result.index_read_gaps.join("\n")));
        }
    }
    if let Some(bound) = result.walk_bound {
        body["walk_stopped_by"] = serde_json::Value::String(
            match bound {
                WalkBound::TimeBudget => "time_budget",
                WalkBound::FileLimit(_) => "file_limit",
                WalkBound::Cancelled => "cancelled",
            }
            .to_string(),
        );
    }
    if result.walk_truncated {
        body["walk_truncated"] = serde_json::Value::Bool(true);
        let note = walk_coverage_note(&result).unwrap_or_else(|| {
            "(Fallback directory walk stopped early: file-count or time budget reached; results may be incomplete.)".to_string()
        });
        body["text"] = serde_json::Value::String(format!("{}\n\n{}", text, note));
    }
    if result.scan_deadline_reached {
        // The scan ran out of time with candidate files still unread, so a
        // missing match here is not evidence of absence.
        body["scan_deadline_reached"] = serde_json::Value::Bool(true);
        body["text"] = serde_json::Value::String(format!(
            "{}\n\n(Search stopped at its {}-second time budget before every candidate file was searched; matches may be missing. Narrow with path or include.)",
            body["text"].as_str().unwrap_or_default(),
            crate::grep_executor::FALLBACK_WALK_BUDGET.as_secs()
        ));
    }
    if scope_presence.is_none() {
        body["text"] = serde_json::Value::String(format!(
            "{}\n\n(Scope probe reached its work bound; whether eligible files exist is unknown.)",
            body["text"].as_str().unwrap_or_default()
        ));
    }
    if let Some(counts) = empty_counts {
        // Say in the text itself that nothing was searched, so an empty scope
        // never reads as a searched directory with zero matches.
        body["text"] = serde_json::Value::String(format!(
            "{}\n\n{}",
            body["text"].as_str().unwrap_or_default(),
            counts.empty_note(!params.include.is_empty() && params.exclude.is_empty())
        ));
        body["files_examined"] = serde_json::json!(counts.examined);
        body["ignored_items"] = serde_json::json!(counts.ignored);
        body["files_excluded_by_patterns"] = serde_json::json!(counts.filtered);
    }
    if result.skipped_foreign_mounts > 0 {
        body["text"] = serde_json::Value::String(format!(
            "{}\n\n(Fallback directory walk skipped {} foreign filesystem mount(s); results may be incomplete.)",
            body["text"].as_str().unwrap_or_default(),
            result.skipped_foreign_mounts
        ));
    }
    if result.missing_on_disk > 0 {
        // The index listed files this checkout does not have, so it is out of
        // date and may also be missing content this checkout does have.
        body["missing_on_disk_dropped"] = serde_json::json!(result.missing_on_disk);
        body["text"] = serde_json::Value::String(format!(
            "{}\n\n({} indexed file(s) were not on disk in this checkout; the index is out of date, so matches in files it has not seen may be missing.)",
            body["text"].as_str().unwrap_or_default(),
            result.missing_on_disk
        ));
    }

    // Disclose the trigram index state and whether this answer came from a
    // filesystem walk instead of the index. A missing or building index never
    // turns into "no matches": the walk above still searched every file.
    body["index"] = if crate::context::confinement::active() {
        serde_json::json!({"trigram": {"status":"fallback", "reason":"confined root walk"}})
    } else {
        trigram_index_disclosure(ctx)
    };
    append_git_index_disclosure(&mut body);
    body["fallback"] = if result.index_status == IndexStatus::Ready {
        serde_json::Value::Null
    } else {
        serde_json::Value::String("filesystem".to_string())
    };
    if result.files_searched == 0 && crate::parent_search::query::still_looking(&parent_gaps) {
        // Nothing was read yet, so no index can be called ready.
        body["index_status"] = serde_json::json!(IndexStatus::Building.as_str());
    }
    crate::parent_search::attach_search_gaps(&mut body, parent_gaps);
    crate::context::confinement::disclose_denied(&mut body);
    if !missing_roots.is_empty() {
        let count = missing_roots.len();
        let noun = if count == 1 { "path" } else { "paths" };
        let normalize = crate::path_identity::normalize_path;
        let root = normalize(&project_root);
        let configured_root = ctx.config().project_root.as_deref().map(normalize);
        let names = missing_roots
            .iter()
            .map(|missing| {
                let missing = normalize(missing);
                let display_root = configured_root
                    .as_deref()
                    .filter(|configured| missing.starts_with(configured))
                    .unwrap_or(&root);
                display_path(&missing, display_root)
            })
            .collect::<Vec<_>>()
            .join(", ");
        let text = body["text"].as_str().unwrap_or_default();
        body["text"] = serde_json::json!(format!(
            "{text}\n\nSkipped {count} {noun} not found: {names}"
        ));
    }
    if let Some(documents) = &document_result {
        documents::disclose(&mut body, &documents.report, &project_root);
        if result.total_matches == 0 {
            if let Some(note) = documents.report.omitted.note(true) {
                documents::append(&mut body, &note);
            }
        }
    }

    if let Some(mut envelope) = crate::list_surfaces::grep::build_grep_envelope(&body) {
        // `offset` is a knob only while this page has a next one: after the
        // last row, or once the accepted offset range is exhausted, offset
        // cannot reach more rows; `path` and `include` still can.
        if next_offset.is_none() {
            envelope.narrow.retain(|knob| knob != "offset");
        }
        body["matches_list_envelope"] = serde_json::to_value(&envelope).unwrap_or_default();
    }

    let service_ms = total_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    match result.index_status {
        crate::search_index::IndexStatus::Ready => {
            let status =
                if result.truncated || result.walk_truncated || result.scan_deadline_reached {
                    "partial"
                } else {
                    "ok"
                };
            ctx.note_index_query(
                crate::logging::IndexPlane::Search,
                "grep",
                service_ms,
                status,
            );
        }
        crate::search_index::IndexStatus::Building => {
            ctx.note_index_query(
                crate::logging::IndexPlane::Search,
                "grep",
                service_ms,
                "building",
            );
        }
        crate::search_index::IndexStatus::Fallback | crate::search_index::IndexStatus::Disabled => {
        }
    }

    let mut response = Response::success(&req.id, body);
    response.notices.read_from_disk =
        result.files_read_directly > 0 && result.files_read_directly == result.files_searched;
    if matches!(result.index_status, crate::search_index::IndexStatus::Ready) {
        let roots = scope
            .roots
            .iter()
            .map(|root| root.search_root.clone())
            .collect::<Vec<_>>();
        crate::data_layer::surfaces::disclose_index_gaps(ctx, &roots, &mut response);
    }
    disclose_pattern_repair(&mut response.data, repair.as_ref());
    if let (Some(slot), Some(page)) = (slot, captured) {
        let folder = (!scope.multi_root && file_roots.is_empty())
            .then(|| scope.roots.first())
            .flatten()
            .map(|root| root.search_root.clone());
        slot.store_with("grep", || {
            Some(crate::capture::Facts::Grep(page.finish(
                folder,
                offset,
                &result,
                &output,
                response.data["complete"].as_bool() == Some(true),
                repair.is_none() && empty_counts.is_none(),
            )))
        });
    }
    response
}

pub(super) fn disclose_pattern_repair(
    body: &mut serde_json::Value,
    repair: Option<&PatternRepair>,
) {
    let Some(repair) = repair else { return };
    let mut characters = Vec::new();
    for ch in &repair.escaped {
        if !characters.contains(ch) {
            characters.push(*ch);
        }
    }
    let meaning = if characters.len() == 1 {
        "a plain character"
    } else {
        "plain characters"
    };
    let characters = characters
        .iter()
        .map(|ch| format!("`{ch}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let displayed = repair
        .pattern_used
        .replace('\r', "\\r")
        .replace('\n', "\\n");
    let text = body["text"].as_str().unwrap_or_default();
    body["text"] = serde_json::json!(format!(
        "Read {characters} as {meaning}, because the pattern isn't a valid regular expression otherwise: `{displayed}`\n{text}"
    ));
    body["pattern_used"] = serde_json::json!(repair.pattern_used);
}

/// The path of a search that names exactly one place.
fn saved_output_candidate(params: &serde_json::Value) -> Option<&str> {
    let path = params.get("path")?;
    path.as_str().or_else(|| match path.as_array()?.as_slice() {
        [only] => only.as_str(),
        _ => None,
    })
}

pub(super) fn closed_cortexkit_data_path(path: &Path, _: &Path) -> bool {
    crate::project_content::is_cortexkit_data_outside_carveouts(path)
}

fn held_text_source(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
) -> Option<(PathBuf, crate::data_layer::host::TextSource)> {
    let (root, reader) = ctx.held_project_folder(req.session(), path)?;
    ctx.validate_index_member(
        &req.id,
        req.session(),
        &root,
        crate::context::WorkerSearchTool::Grep,
    )
    .ok()?;
    let checkout = reader.project_folder_checkout()?;
    let (status, view) = checkout.checkout().status_view();
    let view = view.filter(|_| status.text == crate::data_layer::checkout::PlaneStatus::Ready)?;
    super::data_callgraph::folder_readable(
        req,
        ctx,
        &reader,
        view.clone(),
        crate::context::WorkerSearchTool::Grep,
    )
    .then_some((root, crate::data_layer::host::TextSource { view, checkout }))
}

fn checkout_status_for_named_file(
    ctx: &AppContext,
    scope: &grep_executor::GrepScope,
) -> IndexStatus {
    use crate::data_layer::surfaces::{self, BUILDING, READY};

    // A named file is always read directly. The count line can read checkout
    // readiness separately because its label does not describe the source.
    if !matches!(scope.roots.as_slice(), [root] if root.use_index)
        || crate::data_layer::read_fence::active()
        || ctx.cache_unavailable_reason().is_some()
    {
        return IndexStatus::Fallback;
    }
    match surfaces::report(ctx).map(|report| report.text.status) {
        Some(READY) => IndexStatus::Ready,
        Some(BUILDING) => IndexStatus::Building,
        _ => IndexStatus::Fallback,
    }
}

/// `{"trigram": {status, reason}}` for grep/glob responses, from the shared
/// engine observation. Reading it never starts a build.
pub(crate) fn trigram_index_disclosure(ctx: &AppContext) -> serde_json::Value {
    serde_json::json!({
        "trigram": crate::feature_status::observed_index_status(
            ctx,
            ctx,
            crate::feature_status::IndexPlane::Trigram,
        )
        .consumer_json(),
    })
}

pub(crate) fn append_git_index_disclosure(body: &mut serde_json::Value) {
    if let Some(reason) = body["index"]["trigram"]["reason"]
        .as_str()
        .filter(|reason| crate::feature_status::is_git_identity_unavailable(reason))
    {
        let text = body["text"].as_str().unwrap_or_default();
        body["text"] = serde_json::json!(format!("{text}\ntrigram: unavailable: {reason}"));
    }
}

pub(crate) fn format_grep_text(result: &GrepResult, project_root: &Path) -> String {
    // Preserve the incoming match order (callers sort by mtime-desc upstream via
    // sort_grep_matches_by_mtime_desc). A BTreeMap here would re-sort groups
    // alphabetically by path and silently discard that ordering — both wasting
    // the upstream sort and giving a different ordering contract than the
    // semantic path, which groups in result order. Group by file preserving
    // first-appearance order instead.
    let mut group_order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<&GrepMatch>> = HashMap::new();

    for grep_match in &result.matches {
        // Use relative path within project, absolute otherwise
        let display_path = grep_match
            .file
            .strip_prefix(project_root)
            .unwrap_or(&grep_match.file)
            .display()
            .to_string();
        if !groups.contains_key(&display_path) {
            group_order.push(display_path.clone());
        }
        groups.entry(display_path).or_default().push(grep_match);
    }

    let mut sections = Vec::new();

    for file in &group_order {
        let matches = &groups[file];
        let mut section = aft_base::windows_path::display_path_text(Path::new(file)).into_owned();
        let display_count = if matches.len() > MAX_MATCHES_PER_FILE {
            MAX_DISPLAY_MATCHES_PER_FILE
        } else {
            matches.len()
        };

        for grep_match in matches.iter().take(display_count) {
            section.push('\n');
            section.push_str(&documents::row(
                grep_match,
                &truncate_line_text(&grep_match.line_text),
                file,
            ));
        }

        if matches.len() > MAX_MATCHES_PER_FILE {
            section.push_str(&format!(
                "\n... and {} more matches",
                matches.len() - MAX_DISPLAY_MATCHES_PER_FILE
            ));
        }

        sections.push(section);
    }

    let footer = grep_footer(result);

    if sections.is_empty() {
        footer
    } else {
        format!("{}\n\n{}", sections.join("\n\n"), footer)
    }
}

/// The footer of `format_grep_text`, which aft_search still prints. The grep
/// tool itself prints `grep_tool_footer`, with real plurals.
fn grep_footer(result: &GrepResult) -> String {
    // Wholesale-singular ("40 match across 4 file") — the `(es)`/`(s)` plural
    // parentheticals were pure per-call token tax for zero agent value. The
    // `[index: ready]` tag is dropped on the common ready path (absence == ready,
    // mirroring the aft_search precedent); non-ready states keep a label because
    // "building"/"fallback"/"disabled" is a real completeness signal the agent
    // needs (results may be partial).
    // When the search stopped at the result cap, the count is a floor, not the
    // true total — say so in the agent-facing text (the JSON already carries
    // `truncated`). Otherwise the agent reads "Found N match" as exhaustive.
    format!(
        "Found {} match across {} file{}",
        result.total_matches,
        result.files_with_matches,
        grep_footer_tags(result)
    )
}

/// The tags `format_grep_text`'s footer puts after its counts: ` (capped)`
/// when the count is a floor, then ` [index: <status>]` unless the index was
/// ready. aft_search's ranked regex page ends its own count line with them.
pub(crate) fn grep_footer_tags(result: &GrepResult) -> String {
    let cap_note = if result.truncated { " (capped)" } else { "" };
    match result.index_status {
        IndexStatus::Ready => cap_note.to_string(),
        other => format!("{cap_note} [index: {}]", index_status_label(other)),
    }
}

/// The footer the grep tool prints. A fallback directory walk says how much
/// it covered: a zero next to "[index: building]" alone could mean either
/// "no match anywhere" or "the walk never got there".
fn grep_tool_footer(result: &GrepResult, display_status: IndexStatus) -> String {
    let found = found_matches_phrase(result.total_matches, result.files_with_matches);
    let cap_note = if result.truncated || result.scan_deadline_reached {
        " (capped)"
    } else {
        ""
    };
    if display_status == IndexStatus::Ready {
        return format!("{found}{cap_note}");
    }
    format!(
        "{found}{cap_note} [index: {}; {}]",
        index_status_label(display_status),
        direct_read_coverage(result)
    )
}

/// The fields behind [`ignored_scope_note`].
pub(super) fn attach_ignored_entries(
    body: &mut serde_json::Value,
    entries: &grep_executor::IgnoredScopeEntries,
) {
    body["ignored_entries"] = serde_json::json!(entries.names);
    body["ignored_entries_total"] =
        serde_json::json!((!entries.truncated).then_some(entries.total));
    body["ignored_entries_truncated"] =
        serde_json::json!(entries.truncated || entries.total > entries.names.len());
    if let Some(envelope) = crate::list_surfaces::grep::build_ignored_entries_envelope(body) {
        body["ignored_entries_list_envelope"] = serde_json::to_value(envelope).unwrap_or_default();
    }
}

pub(super) fn ignored_scope_note(entries: &grep_executor::IgnoredScopeEntries) -> Option<String> {
    if entries.names.is_empty() {
        return None;
    }
    let mut names = entries.names.join(", ");
    if entries.truncated {
        names.push_str(" and more");
    } else if entries.total > entries.names.len() {
        names.push_str(&format!(
            " and {} more",
            entries.total - entries.names.len()
        ));
    }
    Some(format!(
        "Not searched (ignore rules): {names} in this folder. Name a path inside one to search it."
    ))
}

/// `Found 1 match in 1 file`, `Found 2 matches in 1 file`, `Found 3 matches
/// across 2 files`: the grep tool's count sentence, in plain English.
pub(crate) fn found_matches_phrase(matches: usize, files: usize) -> String {
    let matches = if matches == 1 {
        "1 match".to_string()
    } else {
        format!("{matches} matches")
    };
    let preposition = if files <= 1 { "in" } else { "across" };
    format!("Found {matches} {preposition} {}", plural(files, "file"))
}

/// How much of the scope a direct (non-index) read covered, for the footer.
fn direct_read_coverage(result: &GrepResult) -> String {
    let files = result.files_read_directly;
    if let Some(bound) = result.walk_bound {
        return format!(
            "incomplete: checked {} before {}",
            plural(files, "file"),
            walk_bound_phrase(bound)
        );
    }
    if result.scan_deadline_reached {
        return format!(
            "incomplete: stopped at the {}-second time budget",
            crate::grep_executor::FALLBACK_WALK_BUDGET.as_secs()
        );
    }
    if result.truncated || result.engine_capped {
        // The search stopped collecting once it had enough matches, so some
        // files were never read; the "(capped)" count already says the total
        // is a floor.
        return format!(
            "stopped at the match limit after searching {} directly",
            plural(files, "file")
        );
    }
    if files == 1 || !result.index_read_gaps.is_empty() || crate::bounded_io::has_skipped_files() {
        return format!("searched {} directly", plural(files, "file"));
    }
    format!("searched all {files} files directly")
}

fn walk_bound_phrase(bound: WalkBound) -> String {
    match bound {
        WalkBound::TimeBudget => "the walk's time budget ran out".to_string(),
        WalkBound::FileLimit(limit) => format!("the walk's {limit}-file limit"),
        WalkBound::Cancelled => "the request was cancelled".to_string(),
    }
}

/// Cut a matching line at `GREP_MAX_LINE_CHARS` characters and mark the cut.
/// Returns the printable text and whether it was cut.
pub(crate) fn truncate_grep_line(text: &str) -> (String, bool) {
    match text.char_indices().nth(GREP_MAX_LINE_CHARS) {
        None => (text.to_string(), false),
        Some((byte_index, _)) => {
            let end = aft_base::text_boundary::preserve_token_boundaries(
                text.as_bytes(),
                0..byte_index,
                GREP_MAX_LINE_CHARS,
            )
            .end;
            (
                format!("{}{}", &text[..end], GREP_LINE_TRUNCATED_MARKER),
                true,
            )
        }
    }
}

pub(crate) fn truncate_line_text(text: &str) -> String {
    let Some((end, _)) = text.char_indices().nth(MAX_LINE_CHARS) else {
        return text.to_string();
    };
    let end =
        aft_base::text_boundary::preserve_token_boundaries(text.as_bytes(), 0..end, MAX_LINE_CHARS)
            .end;
    format!("{}…", &text[..end])
}

/// Rows of the first page of a result too large to print whole.
const FIRST_PAGE_ROWS: usize = 40;
/// Byte budget for the rows of that first page.
const FIRST_PAGE_BYTES: usize = 12 * 1024;
/// A result with at most this many printed rows, whose rows also fit
/// `WHOLE_RESULT_BYTES`, prints whole in one reply with no file summary.
const WHOLE_RESULT_ROWS: usize = 100;
const WHOLE_RESULT_BYTES: usize = 16 * 1024;
/// Rows per file on the first page of a multi-file result. Rows are dealt
/// round-robin, one per file per round, and the first page stops after this
/// many rounds, so it samples every file instead of filling up from the few
/// files with the most lines.
const FIRST_PAGE_ROUNDS: usize = 5;
/// Files listed one by one in the files-first summary, most lines first.
const SUMMARY_FILES_LISTED: usize = 25;
/// Folders named in the summary's roll-up of the files not listed.
const SUMMARY_FOLDERS_LISTED: usize = 6;
/// Counted-only entries printed one per row. Past this, the first
/// `COUNTED_ENTRIES_LISTED - 1` are printed and the rest fold into one row
/// per kind and marker.
const COUNTED_ENTRIES_LISTED: usize = 8;
/// Counted-kind lines are printed instead of counted when there are this few
/// of them (and their text fits `HANDFUL_BYTES`): listing them would cost
/// about as much as printing them.
const HANDFUL_ROWS: usize = 10;
const HANDFUL_BYTES: usize = 2 * 1024;

/// One matching file and its matches, in result order.
struct MatchingFile<'a> {
    file: &'a Path,
    display: String,
    matches: Vec<&'a GrepMatch>,
    kind: FileKind,
}

impl MatchingFile<'_> {
    fn file_name(&self) -> String {
        self.file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// What the caller asked for that decides how a grep page is laid out.
pub(crate) struct GrepPageRequest<'a> {
    pub project_root: &'a Path,
    pub include: &'a [String],
    /// Search roots that are files: naming a file as `path` prints its lines
    /// whatever its kind.
    pub file_roots: &'a [PathBuf],
    pub single_file_checkout_status: Option<IndexStatus>,
    pub offset: usize,
    /// `max_results` when the caller set it: every page then holds that many
    /// rows, with no first-page summary sizing.
    pub explicit_page_rows: Option<usize>,
    pub ignored_scope_note: Option<&'a str>,
}

/// One rendered grep page and the counts its JSON reply and list envelope
/// report.
pub(crate) struct GrepPageOutput {
    whole_output: bool,
    /// Reply text before the walk and index notes `handle_grep` appends.
    pub text: String,
    /// The page's rows in display order, before the byte budget applied.
    pub page: Vec<GrepMatch>,
    row_texts: RowTexts,
    /// Rows of `page` that fit the byte budget and were printed.
    pub rendered: usize,
    pub lines_truncated: usize,
    pub next_offset: Option<usize>,
    /// Rows grep prints across all pages: every match except the lines left
    /// counted only (counted kinds printed by the handful or only-counted
    /// rules are included).
    pub display_total: usize,
    /// Matching lines counted, not printed, and the files holding them.
    pub counted_matches: usize,
    pub counted_files: Vec<(String, usize, ContentKind)>,
    summary_files: Vec<PathBuf>,
    counted_paths: Vec<PathBuf>,
}

impl GrepPageOutput {
    fn named_files(&self) -> impl Iterator<Item = &Path> {
        self.page
            .iter()
            .map(|row| row.file.as_path())
            .chain(self.summary_files.iter().map(PathBuf::as_path))
            .chain(self.counted_paths.iter().map(PathBuf::as_path))
    }

    fn matches_json(&self) -> Vec<serde_json::Value> {
        self.page
            .iter()
            .map(|m| {
                let mut row = match_to_json(m);
                if line_text_was_cut(&m.line_text) {
                    row["line_truncated"] = serde_json::Value::Bool(true);
                    let text = self.row_texts.text(m);
                    // The renderer uses the original prefix when no window is available.
                    if text != m.line_text {
                        row["line_window"] = serde_json::Value::from(text);
                    }
                }
                row
            })
            .collect()
    }
}

#[cfg(test)]
pub(crate) fn grep_page_output(
    result: &GrepResult,
    request: &GrepPageRequest<'_>,
) -> GrepPageOutput {
    render_grep_page(result, request, None)
}

/// Lay out one page of a grep result: decide which files print their lines
/// and which are only counted, deal rows round-robin by file, cut the page,
/// and write the text with its summary, counted-only block, footer and
/// continuation.
fn render_grep_page(
    result: &GrepResult,
    request: &GrepPageRequest<'_>,
    mut capture: Option<&mut capture::Page>,
) -> GrepPageOutput {
    let mut files = group_by_file(&result.matches, request.project_root);
    let mut kinds = FileKindCache::new();
    for file in &mut files {
        file.kind = kinds.classify_searched(
            request.project_root,
            file.file,
            result.file_kinds.get(file.file),
        );
    }

    let mut shown = Vec::new();
    let mut counted = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let targeted = request.file_roots.iter().any(|root| root == file.file)
            || include_targets(request.include, &file.kind, &file.file_name());
        if file.kind.content.is_counted() && !targeted {
            counted.push(index);
        } else {
            shown.push(index);
        }
    }

    let mut texts = RowTexts::default();
    let counted_rows: usize = counted
        .iter()
        .map(|&index| files[index].matches.len())
        .sum();
    // A handful of counted-kind lines costs about what listing them costs,
    // so they are printed after the other files instead.
    if !shown.is_empty() && counted_rows > 0 && counted_rows <= HANDFUL_ROWS {
        let rows: Vec<&GrepMatch> = counted
            .iter()
            .flat_map(|&index| files[index].matches.iter().copied())
            .collect();
        texts.prepare(&rows);
        let bytes: usize = rows
            .iter()
            .map(|row| {
                texts.text(row).len() + row.place.as_ref().map_or(0, |place| place.len() + 3)
            })
            .sum();
        if bytes <= HANDFUL_BYTES {
            shown.append(&mut counted);
        }
    }
    let mut only_counted_note = None;
    if shown.is_empty() && !counted.is_empty() {
        let mut kinds: Vec<&str> = counted
            .iter()
            .map(|&index| files[index].kind.content.plural())
            .collect();
        kinds.sort_unstable();
        kinds.dedup();
        only_counted_note = Some(format!(
            "(Only {} matched, so their lines are shown.)",
            kinds.join(" and ")
        ));
        shown.append(&mut counted);
    }

    // Display order: round-robin by file, one row per file per round. A
    // page is a contiguous run of this order, so pages never overlap.
    let order = round_robin_order(&shown, &files);
    let display_total = order.len();
    let offset = request.offset;
    let first = offset == 0;
    let single_file = shown.len() == 1;
    let (row_cap, byte_cap, rounds) = if let Some(rows) = request.explicit_page_rows {
        (rows, GREP_MAX_OUTPUT_BYTES, None)
    } else if first {
        if display_total <= WHOLE_RESULT_ROWS
            && whole_result_bytes(&order, &files, &mut texts) <= WHOLE_RESULT_BYTES
        {
            (display_total, usize::MAX, None)
        } else {
            (
                FIRST_PAGE_ROWS,
                FIRST_PAGE_BYTES,
                (!single_file).then_some(FIRST_PAGE_ROUNDS),
            )
        }
    } else {
        (DEFAULT_MAX_RESULTS, GREP_MAX_OUTPUT_BYTES, None)
    };

    let page_slots: Vec<(usize, usize)> = order
        .iter()
        .skip(offset)
        .take_while(|(_, round)| rounds.is_none_or(|limit| *round < limit))
        .take(row_cap)
        .copied()
        .collect();
    let page: Vec<&GrepMatch> = page_slots
        .iter()
        .map(|&(file, round)| files[file].matches[round])
        .collect();
    texts.prepare(&page);

    let counted_matches: usize = counted
        .iter()
        .map(|&index| files[index].matches.len())
        .sum();
    let mut counted_layout = Vec::new();
    let counted_text = if counted.is_empty() {
        None
    } else if first {
        let mut block = format!(
            "Counted only, not shown: {} in {}. To show them, pass a file below as path, or a pattern below as include.",
            plural(counted_matches, "line"), plural(counted.len(), "file"),
        );
        for row in counted_entries(&counted, &files, request.project_root, capture.is_some()) {
            block.push('\n');
            block.push_str(&row.text);
            if let Some(entry) = row.capture {
                counted_layout.push(entry);
            }
        }
        Some(block)
    } else {
        Some(format!(
            "Counted only, not shown: {} in {} (listed with offset=0).",
            plural(counted_matches, "line"),
            plural(counted.len(), "file")
        ))
    };
    // Reserve the existing summaries and footer inside the page's one byte
    // budget. The transport budget also needs room for finalization notices.
    let display_status = request
        .single_file_checkout_status
        .unwrap_or(result.index_status);
    let footer = grep_tool_footer(result, display_status);
    let first_summary = first.then(|| first_page_summary(&shown, &files));
    let summary_for_budget = first_summary
        .as_ref()
        .map(|summary| summary.text(DEFAULT_MAX_RESULTS));
    let metadata_bytes = counted_text.as_ref().map_or(0, String::len)
        + only_counted_note.as_ref().map_or(0, String::len)
        + footer.len()
        + request.ignored_scope_note.map_or(0, str::len)
        + summary_for_budget.as_ref().map_or(0, String::len)
        + 1024;
    let byte_cap = byte_cap.min(GREP_MAX_OUTPUT_BYTES.saturating_sub(metadata_bytes));
    // The same summaries, joined by blank lines, inside the page's line budget.
    let metadata_lines = [
        counted_text.as_deref(),
        only_counted_note.as_deref(),
        Some(footer.as_str()),
        request.ignored_scope_note,
    ]
    .into_iter()
    .flatten()
    .map(|section| section.lines().count() + 1)
    .sum::<usize>()
        + summary_for_budget
            .as_ref()
            .map_or(0, |text| text.lines().count() + 1)
        + 4;
    let line_cap = crate::tool_output::LIST_BODY_LINES.saturating_sub(metadata_lines);

    // Cut the page at the byte and line budgets, counting each file's header
    // (a blank line and the path) once.
    let mut rendered = 0usize;
    let mut bytes = 0usize;
    let mut lines = 0usize;
    let mut headed = HashSet::new();
    for (slot, row) in page_slots.iter().zip(&page) {
        let mut cost = documents::row(row, texts.text(row), &files[slot.0].display).len() + 1;
        let mut cost_lines = 1;
        if row.place.is_none() && !headed.contains(&slot.0) {
            cost += files[slot.0].display.len() + 2;
            cost_lines += 2;
        }
        if bytes + cost > byte_cap || lines + cost_lines > line_cap {
            break;
        }
        headed.insert(slot.0);
        bytes += cost;
        lines += cost_lines;
        rendered += 1;
    }
    let next = offset.saturating_add(rendered);
    let next_offset =
        (rendered > 0 && next < display_total && next <= MAX_GREP_OFFSET).then_some(next);

    let mut sections = Vec::new();
    let whole_output = only_counted_note.is_none()
        && counted_text.is_none()
        && request.ignored_scope_note.is_none()
        && display_status == IndexStatus::Ready
        && next_offset.is_none()
        && (offset == 0 || rendered != 0);
    let summary_files = if let Some(summary) = first_summary.filter(|_| next_offset.is_some()) {
        sections.push(summary.text(rendered));
        summary.files.into_iter().map(Path::to_path_buf).collect()
    } else {
        Vec::new()
    };
    if let Some(note) = only_counted_note {
        sections.push(note);
    }
    let mut lines_truncated = 0usize;
    if rendered > 0 {
        let (rows_text, cut) = page_rows_text(
            &page_slots[..rendered],
            &shown,
            &files,
            &texts,
            capture.as_deref_mut(),
            request.project_root,
        );
        lines_truncated = cut;
        sections.push(rows_text);
    }
    if let Some(block) = counted_text {
        sections.push(block);
    }
    if let Some(page) = capture {
        page.shown_files = headed.len();
        if first {
            for entry in counted_layout {
                match entry {
                    CountedCapture::Named(members) => {
                        for member in members {
                            page.counted_file(&files[member], request.project_root);
                        }
                    }
                    CountedCapture::Aggregate { files, hits } => {
                        page.counted_aggregate(files, hits)
                    }
                }
            }
        } else {
            page.counted_aggregate(counted.len(), counted_matches);
        }
    }
    sections.push(footer);
    if let Some(note) = request.ignored_scope_note {
        sections.push(note.to_string());
    }
    if let Some(next) = next_offset {
        sections.push(format!("(More lines; continue with offset={next}.)"));
    } else if offset > 0 && rendered == 0 {
        sections.push(format!(
            "(offset={offset} is past the last match; nothing left to show.)"
        ));
    }

    GrepPageOutput {
        whole_output,
        text: sections.join("\n\n"),
        page: page.into_iter().cloned().collect(),
        row_texts: texts,
        rendered,
        lines_truncated,
        next_offset,
        display_total,
        counted_matches,
        summary_files,
        counted_paths: counted
            .iter()
            .map(|&index| files[index].file.to_path_buf())
            .collect(),
        counted_files: counted
            .iter()
            .map(|&index| {
                let file = &files[index];
                (file.display.clone(), file.matches.len(), file.kind.content)
            })
            .collect(),
    }
}

fn group_by_file<'a>(matches: &'a [GrepMatch], project_root: &Path) -> Vec<MatchingFile<'a>> {
    let mut files: Vec<MatchingFile<'a>> = Vec::new();
    let mut index_of: HashMap<&'a Path, usize> = HashMap::new();
    for grep_match in matches {
        let path = grep_match.file.as_path();
        let index = *index_of.entry(path).or_insert_with(|| {
            files.push(MatchingFile {
                file: path,
                display: display_path(path, project_root),
                matches: Vec::new(),
                kind: FileKind {
                    content: ContentKind::Text,
                    test: crate::file_kind::TestRole::None,
                    marker: None,
                },
            });
            files.len() - 1
        });
        files[index].matches.push(grep_match);
    }
    files
}

fn display_path(path: &Path, project_root: &Path) -> String {
    path.strip_prefix(project_root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// `(file, round)` slots, round by round: the first match of every shown
/// file, then the second of every file that has one, and so on. Each round
/// visits only the files that still have rows, so the work grows with the
/// number of stored matches, not with the number of files times the depth
/// of the busiest file.
fn round_robin_order(shown: &[usize], files: &[MatchingFile<'_>]) -> Vec<(usize, usize)> {
    let total: usize = shown.iter().map(|&index| files[index].matches.len()).sum();
    let mut order = Vec::with_capacity(total);
    let mut active: Vec<usize> = shown
        .iter()
        .copied()
        .filter(|&index| !files[index].matches.is_empty())
        .collect();
    let mut round = 0usize;
    while !active.is_empty() {
        for &index in &active {
            #[cfg(test)]
            work_probe::visit_round_robin_slot();
            order.push((index, round));
        }
        round += 1;
        active.retain(|&index| {
            #[cfg(test)]
            work_probe::visit_round_robin_slot();
            files[index].matches.len() > round
        });
    }
    order
}

fn whole_result_bytes(
    order: &[(usize, usize)],
    files: &[MatchingFile<'_>],
    texts: &mut RowTexts,
) -> usize {
    let rows: Vec<&GrepMatch> = order
        .iter()
        .map(|&(file, round)| files[file].matches[round])
        .collect();
    texts.prepare(&rows);
    let row_bytes: usize = rows
        .iter()
        .zip(order)
        .map(|(row, &(file, _))| {
            documents::row(row, texts.text(row), &files[file].display).len() + 1
        })
        .sum();
    let mut headers = HashSet::new();
    let header_bytes: usize = order
        .iter()
        .filter(|(file, round)| {
            files[*file].matches[*round].place.is_none() && headers.insert(*file)
        })
        .map(|(file, _)| files[*file].display.len() + 2)
        .sum();
    row_bytes + header_bytes
}

/// The page's rows grouped under their file headers, files in display
/// order (`shown`) and rows in line order, plus how many printed lines were
/// cut.
fn page_rows_text(
    slots: &[(usize, usize)],
    shown: &[usize],
    files: &[MatchingFile<'_>],
    texts: &RowTexts,
    mut capture: Option<&mut capture::Page>,
    root: &Path,
) -> (String, usize) {
    let mut by_file: Vec<(usize, Vec<usize>)> = Vec::new();
    for &(file, round) in slots {
        match by_file.iter_mut().find(|(index, _)| *index == file) {
            Some((_, rounds)) => rounds.push(round),
            None => by_file.push((file, vec![round])),
        }
    }
    by_file.sort_by_key(|(file, _)| shown.iter().position(|index| index == file));
    let mut cut = 0usize;
    let blocks: Vec<String> = by_file
        .into_iter()
        .map(|(file, mut rounds)| {
            rounds.sort_unstable();
            if let Some(page) = capture.as_deref_mut() {
                page.shown_file(&files[file], &rounds, texts, root);
            }
            let mut block = if files[file].matches[rounds[0]].place.is_none() {
                files[file].display.clone()
            } else {
                String::new()
            };
            for round in rounds {
                let row = files[file].matches[round];
                if line_text_was_cut(&row.line_text) {
                    cut += 1;
                }
                if !block.is_empty() {
                    block.push('\n');
                }
                block.push_str(&documents::row(row, texts.text(row), &files[file].display));
            }
            block
        })
        .collect();
    (blocks.join("\n\n"), cut)
}

/// `<S> lines in <F> files match; the first page shows <P>. Lines per file:`
/// then the files with the most lines, then a per-folder roll-up of the
/// rest, so the reader sees where every printed line is before paging.
#[cfg(test)]
fn files_first_summary(shown: &[usize], files: &[MatchingFile<'_>], rendered: usize) -> String {
    first_page_summary(shown, files).text(rendered)
}

struct FirstPageSummary<'a> {
    counts: String,
    breakdown: String,
    files: Vec<&'a Path>,
}

impl FirstPageSummary<'_> {
    fn text(&self, rendered: usize) -> String {
        format!(
            "{}; the first page shows {rendered}. Lines per file:{}",
            self.counts, self.breakdown
        )
    }
}

fn first_page_summary<'a>(shown: &[usize], files: &[MatchingFile<'a>]) -> FirstPageSummary<'a> {
    let total_rows: usize = shown.iter().map(|&index| files[index].matches.len()).sum();
    let counts = format!(
        "{} in {} {}",
        plural(total_rows, "line"),
        plural(shown.len(), "file"),
        if total_rows == 1 { "matches" } else { "match" },
    );
    let mut ranked: Vec<usize> = shown.to_vec();
    // Stable: files with equal counts keep result order.
    ranked.sort_by_key(|&index| std::cmp::Reverse(files[index].matches.len()));
    let (listed, rest) = ranked.split_at(ranked.len().min(SUMMARY_FILES_LISTED));
    let mut breakdown = String::new();
    for &index in listed {
        breakdown.push_str(&format!(
            "\n{} {}",
            files[index].display,
            files[index].matches.len()
        ));
    }
    if !rest.is_empty() {
        let mut folders: Vec<(String, usize, usize)> = Vec::new();
        let mut folder_indices = HashMap::new();
        for &index in rest {
            let folder = summary_folder(&files[index].display);
            let lines = files[index].matches.len();
            let slot = *folder_indices.entry(folder.clone()).or_insert_with(|| {
                folders.push((folder, 0, 0));
                folders.len() - 1
            });
            folders[slot].1 += 1;
            folders[slot].2 += lines;
        }
        folders.sort_by_key(|(_, _, lines)| std::cmp::Reverse(*lines));
        let mut parts: Vec<String> = folders
            .iter()
            .take(SUMMARY_FOLDERS_LISTED)
            .map(|(folder, count, lines)| format!("{folder} {count}/{lines}"))
            .collect();
        let others = &folders[folders.len().min(SUMMARY_FOLDERS_LISTED)..];
        if !others.is_empty() {
            let count: usize = others.iter().map(|(_, count, _)| count).sum();
            let lines: usize = others.iter().map(|(_, _, lines)| lines).sum();
            parts.push(format!("other folders {count}/{lines}"));
        }
        let rest_lines: usize = rest.iter().map(|&index| files[index].matches.len()).sum();
        breakdown.push_str(&format!(
            "\n+{} more {} ({}), files/lines per folder: {}",
            rest.len(),
            if rest.len() == 1 { "file" } else { "files" },
            plural(rest_lines, "line"),
            parts.join(", ")
        ));
    }
    FirstPageSummary {
        counts,
        breakdown,
        files: listed.iter().map(|&index| files[index].file).collect(),
    }
}

/// The folder a summary roll-up counts a file under: its first two parent
/// folders (`packages/core/`), or `./` for a file at the top, written with
/// the platform's separator like the paths grep prints (`packages\core\` on
/// Windows). The printed path is split in the `/` form of
/// [`include_glob_form`], because Windows prints `\` and a split on `/`
/// alone would put every file under `./`.
fn summary_folder(display: &str) -> String {
    let slashed = include_glob_form(display);
    let parents: Vec<&str> = slashed.split('/').collect();
    let parents = &parents[..parents.len().saturating_sub(1)];
    let separator = std::path::MAIN_SEPARATOR_STR;
    if parents.is_empty() {
        format!(".{separator}")
    } else {
        format!(
            "{}{separator}",
            parents[..parents.len().min(2)].join(separator)
        )
    }
}

/// One counted-only entry: a file by its path, or a pattern that names
/// several files of one kind.
struct CountedEntry {
    label: String,
    content: ContentKind,
    lines: usize,
    /// The counted files this entry stands for.
    members: Vec<usize>,
    marker: Option<&'static str>,
}

struct CountedRow {
    text: String,
    capture: Option<CountedCapture>,
}

enum CountedCapture {
    Named(Vec<usize>),
    Aggregate { files: usize, hits: usize },
}

fn counted_kind_rank(content: ContentKind) -> u8 {
    // Lockfiles first: a version question is the likeliest reason to want
    // a counted line.
    match content {
        ContentKind::Lockfile => 0,
        ContentKind::DataJson => 1,
        ContentKind::Generated | ContentKind::Minified => 2,
        ContentKind::Capture | ContentKind::Text => 3,
    }
}

/// Rows of the counted-only block. Every row names a `path` or an
/// `include` value that prints its files; a pattern is used only when it
/// is checked to name every file it stands for.
fn counted_entries(
    counted: &[usize],
    files: &[MatchingFile<'_>],
    project_root: &Path,
    capture: bool,
) -> Vec<CountedRow> {
    let mut entries = Vec::new();
    let mut singles: Vec<usize> = Vec::new();

    // Files of one kind that share a name fold to `**/<name>`.
    let mut by_name: Vec<((ContentKind, String), Vec<usize>)> = Vec::new();
    for &index in counted {
        let key = (files[index].kind.content, files[index].file_name());
        match by_name.iter_mut().find(|(existing, _)| *existing == key) {
            Some((_, members)) => members.push(index),
            None => by_name.push((key, vec![index])),
        }
    }
    for ((content, name), members) in by_name {
        let label = format!("**/{name}");
        if members.len() > 1 && pattern_names_all(&label, &members, files, project_root) {
            entries.push(entry_for(label, content, &members, files));
        } else {
            singles.extend(members);
        }
    }

    // Files of one kind and marker in one folder fold to
    // `<folder>/*<shared suffix>`.
    let mut by_folder: Vec<((ContentKind, String, Option<&'static str>), Vec<usize>)> = Vec::new();
    for index in singles {
        // The folder goes into an `include` glob, which grep matches against
        // the `/`-separated relative path; a Windows `\` would be read as a
        // literal character and select nothing.
        let display = include_glob_form(&files[index].display);
        let folder = display
            .rsplit_once('/')
            .map(|(folder, _)| folder.to_string())
            .unwrap_or_default();
        let key = (files[index].kind.content, folder, files[index].kind.marker);
        match by_folder.iter_mut().find(|(existing, _)| *existing == key) {
            Some((_, members)) => members.push(index),
            None => by_folder.push((key, vec![index])),
        }
    }
    for ((content, folder, _), members) in by_folder {
        if members.len() > 1 {
            let names: Vec<String> = members
                .iter()
                .map(|&index| files[index].file_name())
                .collect();
            let suffix = shared_dotted_suffix(&names);
            let label = if folder.is_empty() {
                format!("*{suffix}")
            } else {
                format!("{folder}/*{suffix}")
            };
            if pattern_names_all(&label, &members, files, project_root) {
                entries.push(entry_for(label, content, &members, files));
                continue;
            }
        }
        for index in members {
            entries.push(entry_for(
                files[index].display.clone(),
                content,
                &[index],
                files,
            ));
        }
    }

    entries.sort_by(|a, b| {
        counted_kind_rank(a.content)
            .cmp(&counted_kind_rank(b.content))
            .then(b.lines.cmp(&a.lines))
            .then(a.label.cmp(&b.label))
    });
    if entries.len() <= COUNTED_ENTRIES_LISTED {
        return entries
            .into_iter()
            .map(|entry| entry_row(entry, capture))
            .collect();
    }
    let rest = entries.split_off(COUNTED_ENTRIES_LISTED - 1);
    let mut rows: Vec<_> = entries
        .into_iter()
        .map(|entry| entry_row(entry, capture))
        .collect();
    // The rest fold into one row per kind and marker. A row offers an include
    // pattern only when the pattern is checked to select every folded file;
    // otherwise it names the files themselves, so every counted line keeps a
    // value that shows it.
    let mut folded: Vec<((ContentKind, Option<&'static str>), usize, Vec<usize>)> = Vec::new();
    for entry in rest {
        let key = (entry.content, entry.marker);
        match folded.iter_mut().find(|(existing, _, _)| *existing == key) {
            Some((_, lines, members)) => {
                *lines += entry.lines;
                members.extend(entry.members);
            }
            None => folded.push((key, entry.lines, entry.members)),
        }
    }
    for ((content, marker), lines, members) in folded {
        let count = members.len();
        let what = if count == 1 && content == ContentKind::Lockfile {
            content.label().to_string()
        } else if count == 1 {
            format!("{} file", content.label())
        } else {
            content.plural().to_string()
        };
        let include = folded_include_candidates(content, marker)
            .into_iter()
            .find(|pattern| pattern_names_all(pattern, &members, files, project_root));
        let names_files = include.is_none();
        let hint = match include {
            Some(pattern) => format!("include {pattern}"),
            None => format!(
                "paths {}",
                members
                    .iter()
                    .map(|&index| files[index].display.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        rows.push(CountedRow {
            text: format!("+{count} more {what}: {}; {hint}", plural(lines, "line")),
            capture: capture.then(|| {
                if names_files {
                    CountedCapture::Named(members)
                } else {
                    CountedCapture::Aggregate {
                        files: count,
                        hits: lines,
                    }
                }
            }),
        });
    }
    rows
}

/// Include patterns that could select every file of one kind and marker,
/// most specific first. Files decided by path shape or content have no
/// marker, so no pattern names them.
fn folded_include_candidates(content: ContentKind, marker: Option<&'static str>) -> Vec<String> {
    let Some(marker) = marker else {
        return Vec::new();
    };
    if marker.starts_with('.') {
        // `**/*.log*` also selects rotated logs (`app.log.1`).
        vec![format!("**/*{marker}"), format!("**/*{marker}*")]
    } else if content == ContentKind::Lockfile {
        vec![format!("**/{marker}")]
    } else {
        vec![format!("**/*{marker}*")]
    }
}

/// `display` spelled the way `include` globs are matched: grep compares an
/// `include` against the project-relative path with `/` separators, while
/// Windows prints paths with `\`. Elsewhere `\` can be part of a file name,
/// so the path is left as it is.
fn include_glob_form(display: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        std::borrow::Cow::Owned(display.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(display)
    }
}

fn entry_for(
    label: String,
    content: ContentKind,
    members: &[usize],
    files: &[MatchingFile<'_>],
) -> CountedEntry {
    let marker = files[members[0]].kind.marker;
    CountedEntry {
        label,
        content,
        lines: members
            .iter()
            .map(|&index| files[index].matches.len())
            .sum(),
        members: members.to_vec(),
        marker: members
            .iter()
            .all(|&index| files[index].kind.marker == marker)
            .then_some(marker)
            .flatten(),
    }
}

fn entry_row(entry: CountedEntry, capture: bool) -> CountedRow {
    let in_files = if entry.members.len() > 1 {
        format!(" in {} files", entry.members.len())
    } else {
        String::new()
    };
    CountedRow {
        text: format!(
            "{}: {}{in_files} ({})",
            entry.label,
            plural(entry.lines, "line"),
            entry.content.label()
        ),
        capture: capture.then(|| {
            if entry.members.len() == 1 {
                CountedCapture::Named(entry.members)
            } else {
                CountedCapture::Aggregate {
                    files: entry.members.len(),
                    hits: entry.lines,
                }
            }
        }),
    }
}

/// Whether passing `pattern` as `include` prints every member's lines: the
/// glob selects each member's path (relative to the project root, as grep
/// matches `include`), and the pattern names its kind (see
/// [`include_targets`]). An empty member list is never named.
fn pattern_names_all(
    pattern: &str,
    members: &[usize],
    files: &[MatchingFile<'_>],
    project_root: &Path,
) -> bool {
    let patterns = [pattern.to_string()];
    let Ok(filters) = build_path_filters(&patterns, &[]) else {
        return false;
    };
    !members.is_empty()
        && members.iter().all(|&index| {
            filters.matches(project_root, files[index].file)
                && include_targets(&patterns, &files[index].kind, &files[index].file_name())
        })
}

/// The longest suffix all names share, starting at a dot (`.json`,
/// `.stdout.txt`), or empty when they share none.
fn shared_dotted_suffix(names: &[String]) -> String {
    let Some(first) = names.first() else {
        return String::new();
    };
    let mut shared = first.as_str();
    for name in &names[1..] {
        let common = shared
            .chars()
            .rev()
            .zip(name.chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum::<usize>();
        shared = &shared[shared.len() - common..];
    }
    shared
        .find('.')
        .map(|dot| shared[dot..].to_string())
        .unwrap_or_default()
}

/// Whether an `include` value asks for a counted file: some pattern's last
/// `/`-separated part (each brace alternative separately) either is the
/// file's exact name, or, with glob characters removed, ends with the file's
/// marker when that is a suffix (`*.log`, `*.min.js`) or contains it when it
/// is a whole name or a name segment (`**/bun.lock`, `**/*stdout*`). A part
/// made only of wildcards, or a broader extension (`*.js` for a `.min.js`
/// file), does not. A file without a marker is decided by its path shape or
/// content, which no pattern names; only `path` naming the file prints it.
pub(crate) fn include_targets(includes: &[String], kind: &FileKind, file_name: &str) -> bool {
    let Some(marker) = kind.marker else {
        return false;
    };
    let marker = marker.to_ascii_lowercase();
    includes.iter().any(|pattern| {
        let trimmed = pattern.trim_end_matches('/');
        let last = trimmed.rsplit('/').next().unwrap_or(trimmed);
        expand_braces(last).iter().any(|alternative| {
            if !alternative.contains(['*', '?', '[']) && alternative.eq_ignore_ascii_case(file_name)
            {
                return true;
            }
            let literal: String = alternative
                .chars()
                .filter(|c| !matches!(c, '*' | '?' | '[' | ']'))
                .collect::<String>()
                .to_ascii_lowercase();
            if kind.marker_is_suffix() {
                literal.ends_with(&marker)
            } else {
                literal.contains(&marker)
            }
        })
    })
}

/// Every alternative of a glob part with `{a,b}` groups (nested too).
fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else {
        return vec![pattern.to_string()];
    };
    let mut depth = 0usize;
    let mut close = None;
    let mut splits = Vec::new();
    for (index, ch) in pattern[open..].char_indices() {
        let index = open + index;
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(index);
                    break;
                }
            }
            ',' if depth == 1 => splits.push(index),
            _ => {}
        }
    }
    let Some(close) = close else {
        return vec![pattern.to_string()];
    };
    let (head, tail) = (&pattern[..open], &pattern[close + 1..]);
    let mut bounds = vec![open];
    bounds.extend(splits);
    bounds.push(close);
    bounds
        .windows(2)
        .flat_map(|pair| {
            let choice = &pattern[pair[0] + 1..pair[1]];
            expand_braces(&format!("{head}{choice}{tail}"))
        })
        .collect()
}

/// Whether the engine kept a bounded prefix and the truncation marker. A cut
/// that moved back to the start of a key-shaped run leaves fewer characters,
/// and none of that kind at the end; another short line only ends like this.
fn line_text_was_cut(line_text: &str) -> bool {
    line_text
        .strip_suffix(GREP_LINE_TRUNCATED_MARKER)
        .is_some_and(|kept| match kept.chars().count() {
            GREP_MAX_LINE_CHARS => true,
            fewer => {
                fewer < GREP_MAX_LINE_CHARS
                    && !kept.ends_with(|last: char| {
                        u8::try_from(last).is_ok_and(aft_base::text_boundary::is_token_byte)
                    })
            }
        })
}

/// The printed text of each row: the whole line when it is short, else a
/// window of `GREP_MAX_LINE_CHARS` characters around the match. The engine
/// keeps only the start of a long line, so a match past column 1 is windowed
/// from a bounded streaming read, once per file per batch of rows; if
/// the file cannot be read again, the kept start of the line is printed.
#[derive(Default)]
struct RowTexts {
    texts: HashMap<(PathBuf, u32), RowText>,
}

enum RowText {
    Prefix(String),
    Window(RenderedWindow),
}

impl RowTexts {
    fn prepare(&mut self, rows: &[&GrepMatch]) {
        let mut reread: HashMap<&Path, Vec<&GrepMatch>> = HashMap::new();
        for row in rows {
            let key = (row.file.clone(), row.line);
            if self.texts.contains_key(&key) {
                continue;
            }
            if row.place.is_none() && line_text_was_cut(&row.line_text) && row.column > 1 {
                reread.entry(row.file.as_path()).or_default().push(row);
            } else {
                self.texts
                    .insert(key, RowText::Prefix(row.line_text.clone()));
            }
        }
        for (file, rows) in reread {
            let windows = read_line_windows(file, &rows).unwrap_or_default();
            #[cfg(test)]
            work_probe::record(file, |work| work.reads += 1);
            for row in rows {
                let text = windows.get(&row.line).map_or_else(
                    || RowText::Prefix(row.line_text.clone()),
                    |window| RowText::Window(window.clone()),
                );
                self.texts.insert((row.file.clone(), row.line), text);
            }
        }
    }

    fn text<'r>(&'r self, row: &'r GrepMatch) -> &'r str {
        match self.texts.get(&(row.file.clone(), row.line)) {
            Some(RowText::Prefix(text)) => text,
            Some(RowText::Window(window)) => &window.text,
            None => &row.line_text,
        }
    }

    fn window(&self, row: &GrepMatch) -> Option<&RenderedWindow> {
        match self.texts.get(&(row.file.clone(), row.line)) {
            Some(RowText::Window(window)) => Some(window),
            _ => None,
        }
    }
}

fn read_line_windows(
    file: &Path,
    rows: &[&GrepMatch],
) -> std::io::Result<HashMap<u32, RenderedWindow>> {
    let mut wanted = std::collections::BTreeMap::new();
    for row in rows {
        wanted.insert(
            row.line,
            (
                row.column,
                row.match_full_bytes.unwrap_or(row.match_text.len()),
            ),
        );
    }
    let wanted = wanted.into_iter().peekable();
    let mut reader = crate::project_content::reader_bounded_local(file, None)?;
    #[cfg(test)]
    work_probe::record(file, |work| work.line_scans += 1);
    let size = reader.size_at_open();
    let mut read = 0u64;
    let windows = line_windows_from(&mut reader, &mut read, wanted);
    crate::large_read::record(crate::large_read::Site::LineWindows, size, read);
    windows
}

/// [`read_line_windows`]'s scan, counting the bytes it reads in `read`.
fn line_windows_from(
    reader: &mut crate::bounded_io::Reader,
    read: &mut u64,
    mut wanted: std::iter::Peekable<std::collections::btree_map::IntoIter<u32, (u32, usize)>>,
) -> std::io::Result<HashMap<u32, RenderedWindow>> {
    use crate::commands::semantic_search::snippet_bounds::LineWindow;
    let mut windows = HashMap::new();
    let mut line = 1u32;
    let mut window = None;
    let mut gaps = aft_index::zero_gaps::Check::new(b"");
    let mut pending = Vec::new();
    let mut buffer = Vec::new();
    loop {
        let remaining = reader.size_at_open().saturating_sub(*read);
        buffer = reader.chunk(buffer, remaining.min(64 << 10) as usize)?;
        *read += buffer.len() as u64;
        let eof = buffer.is_empty();
        let mut start = 0;
        loop {
            let newline = memchr::memchr(b'\n', &buffer[start..]).map(|index| start + index);
            let end = newline.unwrap_or(buffer.len());
            if let Some(&(next, (column, match_bytes))) = wanted.peek() {
                if line == next {
                    let piece = &buffer[start..end];
                    gaps.push(piece, |_| {});
                    if gaps.saw_gaps() {
                        // The stored prefix already marks gaps. A centered
                        // window uses physical columns, which a mark would shift.
                        window = None;
                        gaps = aft_index::zero_gaps::Check::new(b"");
                        wanted.next();
                        pending.clear();
                    } else {
                        let active =
                            window.get_or_insert_with(|| LineWindow::new(column, match_bytes));
                        pending.extend_from_slice(piece);
                        push_window_bytes(active, &mut pending, eof || newline.is_some());
                        if (active.ready() && !gaps.has_pending_run()) || eof || newline.is_some() {
                            windows.insert(line, window.take().unwrap().finish());
                            gaps = aft_index::zero_gaps::Check::new(b"");
                            wanted.next();
                            pending.clear();
                        }
                    }
                    if wanted.peek().is_none() {
                        return Ok(windows);
                    }
                }
            }
            let Some(end) = newline else {
                break;
            };
            line = line.saturating_add(1);
            start = end + 1;
        }
        if eof {
            return Ok(windows);
        }
    }
}

#[cfg(test)]
mod opened_size_window_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn audit1432_round3_line_window_scan_never_reads_appends_after_open() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("growing.txt");
        for opened in [Vec::new(), b"before".to_vec(), vec![b'x'; (64 << 10) + 7]] {
            std::fs::write(&file, &opened).unwrap();
            let mut reader = crate::project_content::reader_bounded(&file, None, false).unwrap();
            std::fs::OpenOptions::new()
                .append(true)
                .open(&file)
                .unwrap()
                .write_all(b"-appended\nnew appended line\n")
                .unwrap();
            let wanted = std::collections::BTreeMap::from([(1, (1, 1)), (2, (1, 1))]);
            let mut read = 0;
            let windows =
                line_windows_from(&mut reader, &mut read, wanted.into_iter().peekable()).unwrap();
            assert_eq!(
                read,
                opened.len() as u64,
                "the scan must stop at the opened size"
            );
            assert!(
                !windows.contains_key(&2),
                "an appended line must not become a snippet"
            );
            assert!(!windows
                .values()
                .any(|window| window.text.contains("appended")));
            if opened.as_slice() == b"before" {
                assert_eq!(windows[&1].text, "before");
            }
        }
    }
}

fn push_window_bytes(
    window: &mut crate::commands::semantic_search::snippet_bounds::LineWindow,
    pending: &mut Vec<u8>,
    final_piece: bool,
) {
    let mut consumed = 0;
    while consumed < pending.len() {
        match std::str::from_utf8(&pending[consumed..]) {
            Ok(text) => {
                window.push(text);
                consumed = pending.len();
            }
            Err(error) => {
                let valid_end = consumed + error.valid_up_to();
                window.push(std::str::from_utf8(&pending[consumed..valid_end]).unwrap());
                consumed = valid_end;
                match error.error_len() {
                    Some(length) => {
                        window.push("\u{fffd}");
                        consumed += length;
                    }
                    None if final_piece => {
                        window.push("\u{fffd}");
                        consumed = pending.len();
                    }
                    None => break,
                }
            }
        }
    }
    pending.drain(..consumed);
}

/// Byte ranges (without the newline) of the requested 1-based `lines` of
/// `content`, found in one pass over it. Lines past the end are left out.
#[cfg(test)]
fn line_spans(content: &[u8], lines: &[u32]) -> HashMap<u32, (usize, usize)> {
    let mut wanted = lines.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    let mut wanted = wanted.into_iter().peekable();
    let mut spans = HashMap::new();
    let mut newlines = memchr::memchr_iter(b'\n', content);
    let mut line = 1u32;
    let mut start = 0usize;
    while let Some(&next) = wanted.peek() {
        let end = newlines.next().unwrap_or(content.len());
        if line == next {
            spans.insert(line, (start, end));
            wanted.next();
        }
        if end >= content.len() {
            break;
        }
        start = end + 1;
        line += 1;
    }
    spans
}

/// One line's bytes, cut to a window around the character at 1-based
/// `column`.
#[cfg(test)]
fn windowed_line(line: &[u8], column: u32) -> String {
    let mut bytes = line;
    if bytes.ends_with(b"\r") {
        bytes = &bytes[..bytes.len() - 1];
    }
    let text = String::from_utf8_lossy(bytes);
    let anchor = text
        .char_indices()
        .nth(column.saturating_sub(1) as usize)
        .map_or(text.len(), |(index, _)| index);
    crate::commands::semantic_search::snippet_bounds::window_snippet_line(&text, anchor)
}

fn index_status_label(status: IndexStatus) -> &'static str {
    match status {
        IndexStatus::Ready => "ready",
        IndexStatus::Building => "building",
        IndexStatus::Fallback => "fallback",
        IndexStatus::Disabled => "disabled",
    }
}

pub(super) fn match_fields(grep_match: &GrepMatch) -> serde_json::Value {
    // Leave room for a full display window, including UTF-8 and its cut marker.
    const STRUCTURED_LINE_BYTES: usize = 2 * 1024;
    use crate::large_read::MATCH_TEXT_BYTES;
    let mut row = serde_json::json!({
        "line": grep_match.line,
        "column": grep_match.column,
    });
    if let Some(place) = &grep_match.place {
        row["place"] = serde_json::json!(place);
    }
    crate::tool_output::bounded_record_field(
        &mut row,
        "line_text",
        "line",
        &grep_match.line_text,
        STRUCTURED_LINE_BYTES,
    );
    if let Some(full_bytes) = grep_match.match_full_bytes {
        // The scan cut the text the way `bounded_record_field` does.
        row["match_text"] = serde_json::json!(grep_match.match_text);
        row["match_original_bytes"] = serde_json::json!(full_bytes);
        row["match_truncated"] = serde_json::Value::Bool(true);
    } else {
        crate::tool_output::bounded_record_field(
            &mut row,
            "match_text",
            "match",
            &grep_match.match_text,
            MATCH_TEXT_BYTES,
        );
    }
    row
}

pub(super) fn match_to_json(grep_match: &GrepMatch) -> serde_json::Value {
    let mut row = match_fields(grep_match);
    row["file"] = serde_json::json!(grep_match.file.display().to_string());
    row
}

fn string_array_param(params: &serde_json::Value, key: &str) -> Vec<String> {
    raw_string_param(params, key)
        .into_iter()
        .flat_map(split_brace_aware)
        .collect()
}

fn raw_string_param<'a>(params: &'a serde_json::Value, key: &str) -> Vec<&'a str> {
    let Some(value) = params.get(key) else {
        return Vec::new();
    };
    if let Some(values) = value.as_array() {
        values
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect()
    } else {
        value.as_str().into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn cloud_grep_walk_skips_the_file_but_named_grep_opens_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(dir.path());
        let cloud = root.join("cloud.txt");
        let local = root.join("local.txt");
        std::fs::write(&cloud, "needle_cloud\n").unwrap();
        std::fs::write(&local, "needle_local\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let _cloud = aft_base::cloud_files::test_support::mark_cloud_only(&cloud);
        let opens = crate::project_content::Probe::new(&root);
        let grep = |path: &Path| {
            let req = serde_json::from_value(serde_json::json!({
                "id": "cloud-grep", "command": "grep", "path": path, "pattern": "needle_"
            }))
            .unwrap();
            let result = handle_grep(&req, &ctx);
            assert!(result.success, "{result:?}");
            result
        };
        let broad = grep(&root);
        assert!(!opens.paths().contains(&cloud), "{broad:?}");
        assert_eq!(broad.data["complete"], false);
        assert_eq!(broad.data["cloud_only"]["count"], 1);
        assert!(broad.data["text"]
            .as_str()
            .unwrap()
            .contains("needle_local"));
        let named = grep(&cloud);
        assert!(opens.paths().contains(&cloud), "{named:?}");
        assert!(named.data["text"]
            .as_str()
            .unwrap()
            .contains("needle_cloud"));
        assert!(named.data.get("cloud_only").is_none());
    }

    fn grep_facts(slot: &crate::capture::Slot) -> capture::GrepFacts {
        let Some(crate::capture::Facts::Grep(facts)) = slot.take() else {
            panic!("grep did not capture its page");
        };
        facts
    }

    #[test]
    fn external_grep_fallback_only_reads_admitted_members() {
        check_external_grep(0);
    }

    fn check_external_grep(timing_runs: usize) {
        use std::time::Instant;

        let project = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let root = external.path().canonicalize().unwrap();
        // A consent grant carries the path the ask showed, which has no Windows
        // `\\?\` prefix; canonicalize adds one there.
        #[cfg(windows)]
        let root = crate::windows_path::normalize_windows_path(&root);
        let blocked = root.join("blocked.rs");
        std::fs::write(root.join("allowed.rs"), "grep_witness_token\n").unwrap();
        std::fs::write(&blocked, "grep_witness_token\n").unwrap();
        let mut config = crate::config::Config {
            project_root: Some(project.path().canonicalize().unwrap()),
            ..Default::default()
        };
        config.sandbox.read_deny.push(blocked);
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        let _approval =
            crate::access_policy::ask_route_guard(Some(crate::access_policy::AskRoute::Consent {
                once: vec![crate::access_policy::AccessGrant {
                    path: root.clone(),
                    kind: crate::access_policy::GrantKind::Subtree,
                    operation: crate::access_policy::AccessOperation::Read,
                }],
                launch: None,
            }));
        let req = serde_json::from_value(serde_json::json!({
            "id": "external-grep-member-check", "command": "grep",
            "path": root, "pattern": "grep_witness_token",
        }))
        .unwrap();

        let response = if timing_runs == 0 {
            handle_grep(&req, &ctx)
        } else {
            for index in 0..2048 {
                std::fs::write(root.join(format!("source-{index}.rs")), "fn filler() {}\n")
                    .unwrap();
            }
            let CompileResult::Ok(pattern) =
                pattern_compile::compile("grep_witness_token", CompileOpts::default())
            else {
                panic!("the witness pattern must compile");
            };
            let mut unfenced = Vec::new();
            let mut fenced = Vec::new();
            let mut last = None;
            for _ in 0..timing_runs {
                let started = Instant::now();
                let result = grep_executor::fallback_grep_with_limits(
                    project.path(),
                    &root,
                    &root,
                    &pattern,
                    &Default::default(),
                    100,
                    IndexStatus::Fallback,
                    None,
                    grep_executor::fallback_walk_limit(),
                    grep_executor::FALLBACK_WALK_BUDGET,
                );
                unfenced.push(started.elapsed());
                assert_eq!(result.files_searched, 2050);
                assert_eq!(result.matches.len(), 2);

                let started = Instant::now();
                let response = handle_grep(&req, &ctx);
                fenced.push(started.elapsed());
                assert!(response.success, "{response:?}");
                assert_eq!(response.data["total_matches"], 1, "{response:?}");
                last = Some(response);
            }
            unfenced.sort_unstable();
            fenced.sort_unstable();
            let (unfenced, fenced) = (unfenced[timing_runs / 2], fenced[timing_runs / 2]);
            let ratio = fenced.as_secs_f64() / unfenced.as_secs_f64();
            eprintln!("external grep median of {timing_runs}: {unfenced:?} unfenced, {fenced:?} fenced ({ratio:.2}x)");
            assert!(ratio <= 1.5, "fenced grep exceeded 1.5x unfenced grep");
            last.unwrap()
        };
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["total_matches"], 1, "{response:?}");
        assert!(
            response.data.to_string().contains("allowed.rs"),
            "{response:?}"
        );
        assert!(
            !response.data.to_string().contains("blocked.rs"),
            "{response:?}"
        );
    }

    #[test]
    fn grep_ignore_disclosure_wording_is_centralized() {
        let mut entries = grep_executor::IgnoredScopeEntries {
            names: vec![".agents/".to_string(), "target/".to_string()],
            total: 3,
            truncated: false,
        };
        assert_eq!(ignored_scope_note(&entries).unwrap(),
            "Not searched (ignore rules): .agents/, target/ and 1 more in this folder. Name a path inside one to search it.");
        entries.truncated = true;
        assert_eq!(ignored_scope_note(&entries).unwrap(),
            "Not searched (ignore rules): .agents/, target/ and more in this folder. Name a path inside one to search it.");
        entries.names.clear();
        assert!(ignored_scope_note(&entries).is_none());
    }

    #[test]
    fn second_scope_probe_keeps_partial_grep_reply_after_expiry() {
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs"] {
            std::fs::write(dir.path().join(name), "needle\n").unwrap();
        }
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        let req = serde_json::from_value(serde_json::json!({
            "id": "walk-partial", "command": "grep", "path": dir.path(), "pattern": "needle",
        }))
        .unwrap();
        let budget = crate::bounded_io::Budget::after(Duration::from_secs(2));
        let deadline = budget.deadline;
        AFTER_SEARCH.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            }))
        });
        let slot = crate::capture::Slot::new(1 << 20);
        let _capture = crate::capture::enter(Some(slot.clone()));
        let response = crate::bounded_io::with_budget(Some(budget), || {
            aft_engine::test_bridge::search_misc::grep_executor::with_walk_limit(1, || {
                handle_grep(&req, &ctx)
            })
        });
        assert!(
            response.success,
            "partial reply replaced: {:?}",
            response.data
        );
        assert_eq!(response.data["complete"], false);
        assert_eq!(response.data["matches"].as_array().unwrap().len(), 1);
        assert_eq!(response.data["walk_stopped_by"], "file_limit");
        let facts = grep_facts(&slot);
        assert!(!facts.complete);
        assert_eq!(facts.total_hits, 1);
    }

    /// While the index is still building, grep answers from a walk. The reply
    /// must say the walk read every file, so a zero is trustworthy; a bare
    /// "[index: building]" next to the count would leave that unknown.
    #[test]
    fn grep_while_index_builds_says_the_walk_searched_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        for (name, body) in [
            ("a.rs", "fn a() {}\n"),
            ("b.rs", "fn b() {}\n"),
            ("c.rs", "fn c() {}\n"),
        ] {
            std::fs::write(root.join("src").join(name), body).unwrap();
        }
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        // The index store binds the root and its first build waits here.
        let _hold =
            aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(&root);
        aft_engine::test_bridge::display_data::surfaces::bind_for_test(&ctx);
        let req = serde_json::from_value(serde_json::json!({
            "id": "grep-while-building", "command": "grep",
            "pattern": "definitely_absent_token",
        }))
        .unwrap();
        let response = handle_grep(&req, &ctx);
        assert!(response.success, "{:?}", response.data);
        assert_eq!(
            response.data["index_status"], "Building",
            "{:?}",
            response.data
        );
        assert_eq!(
            response.data["text"],
            "Found 0 matches in 0 files [index: building; searched all 3 files directly]",
            "{:?}",
            response.data
        );
        assert_eq!(response.data["complete"], true, "{:?}", response.data);
        assert_eq!(
            response.data["files_read_directly"], 3,
            "{:?}",
            response.data
        );

        // Changes that an index hasn't taken in can't be missing here.
        let mut response = response;
        let answer = response.data.clone();
        use crate::response_finalize::{attach_watcher_gap, WatcherQueryGap};
        attach_watcher_gap(&mut response, Some(WatcherQueryGap::Pending));
        attach_watcher_gap(&mut response, Some(WatcherQueryGap::Unavailable));
        assert_eq!(response.data, answer);
        response.notices.read_from_disk = false;
        attach_watcher_gap(&mut response, Some(WatcherQueryGap::Pending));
        assert_eq!(response.data["complete"], false);
    }

    #[test]
    fn grep_explicit_single_file_keeps_the_checkout_label_in_its_text_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "fn publication_needle() {}\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let assert_rendering = |status, suffix| {
            for path in [
                serde_json::json!("src/lib.rs"),
                serde_json::json!([root.join("src/lib.rs")]),
            ] {
                let request = serde_json::from_value(serde_json::json!({
                    "id": "grep-explicit-file", "command": "grep",
                    "path": path, "pattern": "publication_needle",
                }))
                .unwrap();
                let response = handle_grep(&request, &ctx);
                assert!(response.success, "{}", response.data);
                let display_path = Path::new("src").join("lib.rs");
                let expected = format!(
                    "{}\n1: fn publication_needle() {{}}\n\nFound 1 match in 1 file{suffix}",
                    display_path.display()
                );
                assert_eq!(response.data["text"], expected);
                assert_eq!(
                    crate::subc_format::format_response_unbounded(
                        "grep",
                        &response,
                        &Default::default()
                    ),
                    expected
                );
                assert_eq!(response.data["index"]["trigram"]["status"], status);
                assert_eq!(response.data["index_status"], "Fallback");
                assert_eq!(response.data["fallback"], "filesystem");
                assert_eq!(response.data["files_read_directly"], 1);
            }
        };
        let hold =
            aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(&root);
        aft_engine::test_bridge::display_data::surfaces::bind_for_test(&ctx);
        assert_rendering("building", " [index: building; searched 1 file directly]");
        drop(hold);
        aft_engine::test_bridge::display_data::data_layer::surfaces::serve_text_only_for_test(&ctx);
        assert_rendering("ready", "");
    }

    #[test]
    fn legacy_nul_compatibility_read_walk_and_index() {
        legacy_nul_read_walk_and_index(false);
    }

    #[test]
    fn legacy_nul_compatibility_with_a_later_gap() {
        legacy_nul_read_walk_and_index(true);
    }

    fn legacy_nul_read_walk_and_index(with_gap: bool) {
        use aft_engine::test_bridge::display_data::{data_layer, surfaces};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let log = root.join("output.log");
        let filler = "x".repeat(1_995);
        let mut content = format!("{filler}\nleft\0right\n");
        assert_eq!(content.find('\0'), Some(2_000));
        let extra_row = if with_gap {
            content.push_str(&format!("lost{}resume\n", "\0".repeat(1_500)));
            "3: lost[1,500 zero bytes]resume\n"
        } else {
            ""
        };
        std::fs::write(&log, &content).unwrap();
        let early_nul = root.join("early.log");
        std::fs::write(&early_nul, b"left\0right\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );

        for (start, expected) in [
            (0, format!("1: {filler}\n2: left\0right\n{extra_row}")),
            (2, format!("2: left\0right\n{extra_row}")),
        ] {
            let req = serde_json::from_value(json!({
                "id":"legacy-nul-read", "command":"read", "file":log, "start_line":start,
            }))
            .unwrap();
            let mut req: crate::protocol::RawRequest = req;
            if start == 0 {
                req.params.as_object_mut().unwrap().remove("start_line");
            }
            let reply = super::super::read::handle_read(&req, &ctx);
            assert_eq!(reply.data["content"], expected);
            assert_eq!(reply.data["byte_size"], content.len());
            assert_eq!(reply.data["complete"], true);
            req.params["file"] = json!(early_nul);
            if start != 0 {
                req.params["start_line"] = json!(1);
            }
            let reply = super::super::read::handle_read(&req, &ctx);
            assert_eq!(reply.data["binary"], true);
        }

        let grep = |pattern| {
            let req = serde_json::from_value(json!({
                "id":"legacy-nul-grep", "command":"grep", "path":root, "pattern":pattern,
            }))
            .unwrap();
            let reply = handle_grep(&req, &ctx);
            let row = &reply.data["matches"][0];
            match pattern {
                "lost.*resume" => assert_eq!(reply.data["total_matches"], 0, "{reply:?}"),
                "resume" => {
                    assert_eq!(reply.data["total_matches"], 1, "{reply:?}");
                    assert_eq!(row["line"], 3);
                    assert_eq!(row["column"], 1_505);
                    assert_eq!(row["line_text"], "lost[1,500 zero bytes]resume");
                }
                _ => {
                    assert_eq!(reply.data["total_matches"], 1, "{reply:?}");
                    assert_eq!(row["line"], 2);
                    assert_eq!(row["column"], 1);
                    assert_eq!(row["line_text"], "left\0right");
                    assert_eq!(row["match_text"], "left\0right");
                }
            }
            reply.data["index_status"].clone()
        };
        let hold = data_layer::runtime::hold_builds_for_test(&root);
        surfaces::bind_for_test(&ctx);
        assert_eq!(grep("left.right"), "Building");
        assert_eq!(grep("left\0right"), "Building");
        if with_gap {
            assert_eq!(grep("resume"), "Building");
            assert_eq!(grep("lost.*resume"), "Building");
        }
        drop(hold);
        data_layer::surfaces::serve_text_only_for_test(&ctx);
        assert_eq!(grep("left.right"), "Ready");
        assert_eq!(grep("left\0right"), "Ready");
        if with_gap {
            assert_eq!(grep("resume"), "Ready");
            assert_eq!(grep("lost.*resume"), "Ready");
        }
    }

    #[test]
    fn zero_gap_grep_matches_the_same_rows_with_or_without_the_index() {
        use aft_engine::test_bridge::display_data::{data_layer, surfaces};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let log = root.join("output.log");
        let mut bytes = vec![0; 1_503];
        bytes.extend_from_slice("é ready\nlater ".as_bytes());
        bytes.extend([0; 16]);
        bytes.extend_from_slice(b"ready\n");
        std::fs::write(&log, &bytes).unwrap();
        bytes.extend_from_slice(b"other\0binary\n");
        std::fs::write(root.join("binary.log"), &bytes).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let grep = |path, pattern| {
            let request = serde_json::from_value(json!({
                "id":"zero-gap", "command":"grep", "path":path, "pattern":pattern,
            }))
            .unwrap();
            let reply = handle_grep(&request, &ctx);
            assert!(reply.success, "{reply:?}");
            assert_eq!(reply.data["complete"], true, "{reply:?}");
            reply.data
        };

        let hold = data_layer::runtime::hold_builds_for_test(&root);
        surfaces::bind_for_test(&ctx);
        let walked = grep(json!(root), "ready");
        assert_eq!(walked["index_status"], "Building");
        let rows = walked["matches"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["line"], 1);
        assert_eq!(rows[0]["column"], 1506);
        assert_eq!(rows[0]["line_text"], "[1,503 zero bytes]é ready");
        assert_eq!(rows[1]["line"], 2);
        assert_eq!(rows[1]["column"], 23);
        assert_eq!(rows[1]["line_text"], "later [16 zero bytes]ready");
        assert_eq!(grep(json!(log), "ready")["matches"], walked["matches"]);
        assert_eq!(grep(json!(root), "later .*ready")["total_matches"], 0);
        drop(hold);
        data_layer::surfaces::serve_text_only_for_test(&ctx);

        let indexed = grep(json!(root), "ready");
        assert_eq!(indexed["index_status"], "Ready");
        assert_eq!(indexed["matches"], walked["matches"]);
        assert_eq!(grep(json!(root), "later .*ready")["total_matches"], 0);
    }

    /// Bytes read from each of `files` to name its kind, so far.
    fn kind_reads(files: &[PathBuf]) -> Vec<usize> {
        files
            .iter()
            .map(|file| crate::file_kind::read_probe::bytes_read(file))
            .collect()
    }

    /// Every page of a grep lists the kinds of all matching files. The search
    /// has just read those files, so no page may open them again for that.
    #[test]
    fn grep_names_the_kinds_of_matching_files_from_the_bytes_it_searched() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let mut files = Vec::new();
        let mut add = |name: String, body: String| {
            let path = root.join(name);
            std::fs::write(&path, body).unwrap();
            files.push(path);
        };
        for index in 0..110 {
            add(format!("src_{index:03}.rs"), "fn needle() {}\n".into());
        }
        for index in 0..5 {
            add(
                format!("gen_{index}.ts"),
                "// Code generated by protoc. DO NOT EDIT.\nconst needle = 1;\n".into(),
            );
            add(
                format!("data_{index}.json"),
                format!("{{\"needle\": \"{}\"}}\n", "a".repeat(300)),
            );
            add(
                format!("bundle_{index}.js"),
                format!("needle();{}", "b();".repeat(4096)),
            );
        }
        std::fs::write(&files[0], "fn needle() {}\nfn rare_word() {}\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let grep = |pattern: &str, offset: usize| {
            let request = serde_json::from_value(serde_json::json!({
                "id": "kinds", "command": "grep", "pattern": pattern, "offset": offset,
            }))
            .unwrap();
            let response = handle_grep(&request, &ctx);
            assert!(response.success, "{:?}", response.data);
            response.data
        };
        let assert_answers = |index_status: &str| {
            let before = kind_reads(&files);
            for (offset, rows) in [(0, 40), (40, 70)] {
                let reply = grep("needle", offset);
                assert_eq!(reply["index_status"], index_status, "{reply:?}");
                assert_eq!(reply["total_matches"], 125);
                assert_eq!(reply["display_matches"], 110);
                assert_eq!(reply["rendered_matches"], rows);
                assert_eq!(reply["counted_matches"], 15);
                let counted = reply["counted_files"].as_array().unwrap();
                assert_eq!(counted.len(), 15);
                for file in counted {
                    let name = file["file"].as_str().unwrap();
                    let kind = match name.split_once('_').unwrap().0 {
                        "gen" => "generated",
                        "data" => "JSON data",
                        "bundle" => "minified",
                        other => panic!("{other} files are source"),
                    };
                    assert_eq!(file["kind"], kind, "{name}");
                }
            }
            let rare = grep("rare_word", 0);
            assert_eq!(rare["index_status"], index_status);
            assert_eq!(rare["rendered_matches"], 1);
            assert_eq!(rare["counted_matches"], 0);
            assert_eq!(kind_reads(&files), before, "{index_status}");
        };
        let hold =
            aft_engine::test_bridge::display_data::data_layer::runtime::hold_builds_for_test(&root);
        aft_engine::test_bridge::display_data::surfaces::bind_for_test(&ctx);
        assert_answers("Building");
        drop(hold);
        aft_engine::test_bridge::display_data::data_layer::surfaces::serve_text_only_for_test(&ctx);
        assert_answers("Ready");

        // The counter does see a file that is opened for its kind.
        let before = kind_reads(&files);
        for (file, before) in files.iter().zip(before) {
            crate::file_kind::classify(&root, file, None);
            let length = std::fs::metadata(file).unwrap().len() as usize;
            assert_eq!(
                crate::file_kind::read_probe::bytes_read(file) - before,
                length.min(crate::file_kind::HEAD_BYTES),
                "{}",
                file.display()
            );
        }
    }

    /// The kind belongs to the content that was searched: a file rewritten
    /// between the search and the layout of its answer is not looked at again.
    #[test]
    fn grep_keeps_the_kind_of_the_searched_bytes_when_the_file_changes_afterwards() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let changed = root.join("api.ts");
        std::fs::write(&changed, "const needle = 1;\n").unwrap();
        std::fs::write(root.join("main.ts"), "const needle = 2;\n").unwrap();
        // More lines than are printed for a file that is only counted.
        let generated = format!(
            "// Code generated by protoc. DO NOT EDIT.\n{}",
            "const needle = 1;\n".repeat(HANDFUL_ROWS + 1)
        );
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        ctx.update_config(|config| config.indexes.trigram = false);
        let request = serde_json::from_value(serde_json::json!({
            "id": "changed", "command": "grep", "pattern": "needle",
        }))
        .unwrap();
        AFTER_SEARCH.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                std::fs::write(changed, generated).unwrap()
            }));
        });
        let reply = handle_grep(&request, &ctx);
        assert_eq!(reply.data["rendered_matches"], 2, "{:?}", reply.data);
        assert_eq!(reply.data["counted_matches"], 0);

        let reply = handle_grep(&request, &ctx);
        assert_eq!(reply.data["rendered_matches"], 1, "{:?}", reply.data);
        assert_eq!(reply.data["counted_matches"], HANDFUL_ROWS + 1);
        assert_eq!(reply.data["counted_files"][0]["kind"], "generated");
    }

    fn grep_match(file: &str, line: u32, line_text: &str) -> GrepMatch {
        GrepMatch::new(file, line, 1, line_text.to_string(), "needle".to_string())
    }

    fn grep_result(
        matches: Vec<GrepMatch>,
        total_matches: usize,
        files_searched: usize,
        files_with_matches: usize,
        index_status: IndexStatus,
        truncated: bool,
    ) -> GrepResult {
        GrepResult {
            index_sources_unavailable: false,
            index_read_gaps: Vec::new(),
            matches,
            total_matches,
            files_searched,
            files_with_matches,
            index_status,
            truncated,
            fully_degraded: false,
            engine_capped: false,
            walk_truncated: false,
            skipped_foreign_mounts: 0,
            missing_on_disk: 0,
            scan_deadline_reached: false,
            files_read_directly: 0,
            walk_bound: None,
            file_kinds: HashMap::new(),
        }
    }

    fn root() -> PathBuf {
        PathBuf::from("/project")
    }

    #[test]
    fn grep_deadline_marks_a_zero_match_footer_as_capped() {
        let mut result = grep_result(Vec::new(), 0, 1, 0, IndexStatus::Fallback, false);
        result.scan_deadline_reached = true;
        assert_eq!(
            grep_tool_footer(&result, IndexStatus::Fallback),
            "Found 0 matches in 0 files (capped) [index: fallback; incomplete: stopped at the 10-second time budget]"
        );
        assert_eq!(
            grep_tool_footer(&result, IndexStatus::Ready),
            "Found 0 matches in 0 files (capped)"
        );
    }

    #[test]
    fn list_body_budget_grep_counts_rows_before_the_transport_cap() {
        let rows = (1..=1000)
            .map(|line| grep_match("/project/a.rs", line, &"needle ".repeat(70)))
            .collect();
        let result = grep_result(rows, 1000, 1, 1, IndexStatus::Ready, false);
        let root = root();
        let output = grep_page_output(
            &result,
            &GrepPageRequest {
                project_root: &root,
                include: &[],
                file_roots: &[],
                single_file_checkout_status: None,
                offset: 0,
                explicit_page_rows: Some(1000),
                ignored_scope_note: None,
            },
        );
        assert!(output.rendered > 0 && output.rendered < 1000);
        assert!(output.text.len() <= GREP_MAX_OUTPUT_BYTES);
        assert_eq!(
            output
                .text
                .lines()
                .filter(|line| line
                    .split_once(": ")
                    .is_some_and(|(number, _)| number.parse::<u64>().is_ok()))
                .count(),
            output.rendered
        );
        assert_eq!(output.next_offset, Some(output.rendered));
    }

    #[test]
    fn list_body_budget_grep_stops_short_rows_at_the_line_budget() {
        let rows = (1..=3000)
            .map(|line| grep_match("/project/a.rs", line, "x"))
            .collect();
        let result = grep_result(rows, 3000, 1, 1, IndexStatus::Ready, false);
        let root = root();
        let output = grep_page_output(
            &result,
            &GrepPageRequest {
                project_root: &root,
                include: &[],
                file_roots: &[],
                single_file_checkout_status: None,
                offset: 0,
                explicit_page_rows: Some(3000),
                ignored_scope_note: None,
            },
        );
        // 3,000 short rows fit the byte budget but not the line budget.
        assert!(output.text.len() <= GREP_MAX_OUTPUT_BYTES);
        assert!(
            output.rendered > 1000 && output.rendered < 1600,
            "{}",
            output.rendered
        );
        assert!(
            crate::tool_output::line_count(&output.text) <= crate::tool_output::LIST_BODY_LINES
        );
        assert_eq!(output.next_offset, Some(output.rendered));
        assert!(output.text.ends_with(&format!(
            "(More lines; continue with offset={}.)",
            output.rendered
        )));
    }

    #[test]
    fn grep_offset_ceiling_ends_paging_with_a_narrowing_trailer() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("matches.txt");
        std::fs::write(&file, "needle\n".repeat(100003)).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        for (offset, size, next) in [
            (99999, 1, Some(100000)),
            (100000, 1, None),
            (99999, 2, None),
        ] {
            let req = serde_json::from_value(serde_json::json!({
                "id": "offset-ceiling", "command": "grep", "path": file,
                "pattern": "needle", "offset": offset, "max_results": size,
            }))
            .unwrap();
            let response = handle_grep(&req, &ctx);
            assert!(response.success, "{:?}", response.data);
            assert_eq!(response.data["rendered_matches"], size);
            let text = crate::subc_format::format_response("grep", &response, false);
            if let Some(next) = next {
                assert_eq!(response.data["next_offset"], next);
                assert!(
                    text.contains(&format!("continue with offset={next}")),
                    "{text}"
                );
                continue;
            }
            assert!(
                response.data["next_offset"].is_null(),
                "{:?}",
                response.data
            );
            let trailer = text.lines().last().unwrap();
            assert!(trailer.starts_with(&format!("shown {size} of ")), "{text}");
            assert!(
                trailer.ends_with(" rows (cap) · narrow: path, include"),
                "{text}"
            );
            assert!(!text.contains("continue with offset="), "{text}");
        }
    }

    #[test]
    fn round_robin_work_grows_with_stored_matches_not_with_files_times_depth() {
        // One busy file and many single-match files: dealing rows must not
        // revisit every file for every round of the busiest one.
        let mut matches = Vec::with_capacity(100_000);
        for line in 1..=50_000 {
            matches.push(grep_match("/project/busy.rs", line, "needle"));
        }
        for index in 0..49_999 {
            matches.push(grep_match(
                &format!("/project/single_{index}.rs"),
                1,
                "needle",
            ));
        }
        let files = group_by_file(&matches, &root());
        let shown: Vec<usize> = (0..files.len()).collect();
        work_probe::ROUND_ROBIN_VISITS.with(|visits| visits.set(0));
        let order = round_robin_order(&shown, &files);
        let visits = work_probe::ROUND_ROBIN_VISITS.with(|visits| visits.get());
        assert_eq!(order.len(), matches.len());
        assert!(
            visits <= 2 * matches.len(),
            "visited {visits} slots for {} stored matches",
            matches.len()
        );
        // Round one deals the first row of every file, in file order.
        assert!(order[..files.len()]
            .iter()
            .enumerate()
            .all(|(position, &(file, round))| file == position && round == 0));
        assert!(order[files.len()..]
            .iter()
            .enumerate()
            .all(|(position, &(file, round))| file == 0 && round == position + 1));
    }

    #[test]
    fn grep_path_exclusions_apply_before_the_store_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("vendor")).unwrap();
        std::fs::write(root.join("vendor/a.ts"), "needle\n".repeat(5)).unwrap();
        for path in ["z.ts", "z.tsx", "z.txt"] {
            std::fs::write(root.join(path), "needle\n").unwrap();
        }
        let ctx = crate::test_context(
            crate::context::default_language_provider_factory(),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        work_probe::set_store_cap(&root, 4);
        let grep = |include: &str, exclude: &[&str]| {
            let req = serde_json::from_value(serde_json::json!({
                "id": "path-exclusions", "command": "grep", "pattern": "needle",
                "include": include, "exclude": exclude, "max_results": 4,
            }))
            .unwrap();
            let response = handle_grep(&req, &ctx);
            assert!(response.success, "{response:?}");
            response.data
        };
        let control = grep("**/*.{ts,tsx}", &[]);
        assert_eq!(control["truncated"], true, "{control}");
        assert_eq!(control["matches"].as_array().unwrap().len(), 4, "{control}");
        assert!(
            control["matches"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| { Path::new(row["file"].as_str().unwrap()).ends_with("vendor/a.ts") }),
            "{control}"
        );

        for (include, exclude, expected) in [
            ("**/*.{ts,tsx},!**/vendor/**", &[][..], 2),
            ("!**/vendor/**", &[][..], 3),
            ("!**/vendor/**", &["**/*.txt"][..], 2),
        ] {
            let reply = grep(include, exclude);
            assert_eq!(reply["total_matches"], expected, "{reply}");
            assert_eq!(reply["truncated"], false, "{reply}");
            let mut names: Vec<_> = reply["matches"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    Path::new(row["file"].as_str().unwrap())
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                })
                .collect();
            names.sort_unstable();
            assert_eq!(names, ["z.ts", "z.tsx", "z.txt"][..expected]);
        }
    }

    #[test]
    fn capped_search_keeps_the_same_rows_whatever_order_files_arrive() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for index in 0..12 {
            std::fs::write(
                root.join(format!("part_{index:02}.txt")),
                "needle\n".repeat(10),
            )
            .unwrap();
        }
        // 120 matches against a store cap of 50: which 50 are kept must not
        // depend on the order the files reach the search.
        work_probe::set_store_cap(&root, 50);
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let stored_rows = |reversed: bool| {
            aft_engine::test_bridge::search_misc::set_grep_scan_order(&root, reversed);
            let req = serde_json::from_value(serde_json::json!({
                "id": "capped-order", "command": "grep", "pattern": "needle",
                "max_results": 1000,
            }))
            .unwrap();
            let response = handle_grep(&req, &ctx);
            assert!(response.success, "{:?}", response.data);
            assert_eq!(response.data["truncated"], true, "{:?}", response.data);
            response.data["matches"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row["file"].as_str().unwrap().to_string(),
                        row["line"].as_u64().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let forward = stored_rows(false);
        let reversed = stored_rows(true);
        assert_eq!(forward.len(), 50);
        assert_eq!(forward, reversed);
    }

    #[test]
    fn path_ordered_indexed_scan_keeps_the_first_rows_by_path_on_any_thread_count() {
        // 600 files (three batches) of 3 matches against a cap of 1,000: the
        // kept rows must be the first 1,000 by path and line, however many
        // threads finish the files of a batch in whatever order, and whatever
        // order the index lists the candidate files in.
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for index in 0..600 {
            std::fs::write(root.join(format!("f{index:04}.txt")), "needle\n".repeat(3)).unwrap();
        }
        let index = aft_engine::test_bridge::search_misc::search_index_fixture::build(&root);
        let snapshot = index.snapshot();
        let pattern = compiled_literal("needle");
        let query = aft_engine::test_bridge::search_misc::decompose_grep_pattern(&pattern);
        let filters = build_path_filters(&[], &[]).unwrap();
        let every_row: Vec<(PathBuf, u32)> = (0..600)
            .flat_map(|index| {
                let file = root.join(format!("f{index:04}.txt"));
                (1..=3).map(move |line| (file.clone(), line))
            })
            .collect();
        let expected = &every_row[..1000];
        for (threads, reversed) in [(1, false), (8, false), (1, true), (8, true)] {
            aft_engine::test_bridge::search_misc::set_grep_scan_order(&root, reversed);
            let pool = rayon::ThreadPoolBuilder::new()
                .thread_name(|index| format!("aft-rayon-grep-test-{index}"))
                .num_threads(threads)
                .build()
                .unwrap();
            let (result, _) = pool
                .install(|| {
                    snapshot.search_grep_profiled_with_filters_and_query_in_order(
                        &pattern,
                        &query,
                        &filters,
                        &root,
                        1000,
                        None,
                        GrepScanOrder::Path,
                    )
                })
                .expect("grep over a test index");
            assert!(result.truncated, "{threads} threads, reversed {reversed}");
            let mut kept: Vec<(PathBuf, u32)> = result
                .matches
                .iter()
                .map(|row| (row.file.clone(), row.line))
                .collect();
            kept.sort();
            assert_eq!(kept, expected, "{threads} threads, reversed {reversed}");
        }
    }

    #[test]
    fn path_ordered_indexed_scan_of_dense_files_holds_at_most_its_row_budget() {
        // 256 files of 100,000 matching lines each against the default store
        // cap of 100,100. Every file of the batch keeping all the lines the
        // cap needs would hold 25.6 million rows to keep 100,100.
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let content = "x\n".repeat(100_000);
        for index in 0..256 {
            std::fs::write(root.join(format!("dense_{index:03}.txt")), &content).unwrap();
        }
        let index = aft_engine::test_bridge::search_misc::search_index_fixture::build(&root);
        let snapshot = index.snapshot();
        let pattern = compiled_literal("x");
        let query = aft_engine::test_bridge::search_misc::decompose_grep_pattern(&pattern);
        let filters = build_path_filters(&[], &[]).unwrap();
        let max_results = 100_100;
        aft_engine::test_bridge::search_misc::take_path_order_held_rows(&root);
        let (result, _) = snapshot
            .search_grep_profiled_with_filters_and_query_in_order(
                &pattern,
                &query,
                &filters,
                &root,
                max_results,
                None,
                GrepScanOrder::Path,
            )
            .expect("grep over a test index");
        let peak = aft_engine::test_bridge::search_misc::take_path_order_held_rows(&root);
        assert!(
            peak <= max_results + aft_engine::test_bridge::search_misc::PATH_ORDER_BATCH_ROW_BUDGET,
            "held {peak} rows at once"
        );
        assert!(!result.scan_deadline_reached, "{result:?}");
        assert!(result.truncated);
        let first = root.join("dense_000.txt");
        let second = root.join("dense_001.txt");
        let expected: Vec<(PathBuf, u32)> = (1..=100_000)
            .map(|line| (first.clone(), line))
            .chain((1..=100).map(|line| (second.clone(), line)))
            .collect();
        let mut kept: Vec<(PathBuf, u32)> = result
            .matches
            .iter()
            .map(|row| (row.file.clone(), row.line))
            .collect();
        kept.sort();
        assert_eq!(kept, expected);
    }

    #[test]
    fn path_ordered_batch_keeps_the_same_rows_as_keeping_everything_the_cap_needs() {
        // Files of 0 to 7 matching lines, each keeping at most 2 in the batch:
        // whatever the cap, the kept rows must be the first by file and line,
        // as if every file had kept all the lines the cap still needs.
        let line_counts = [3usize, 0, 1, 7, 2, 5, 0, 4];
        let every_row: Vec<(usize, usize)> = line_counts
            .iter()
            .enumerate()
            .flat_map(|(file, &count)| (1..=count).map(move |line| (file, line)))
            .collect();
        let rows_of = |file: usize, limit: usize| {
            let rows: Vec<(usize, usize)> = (1..=line_counts[file].min(limit))
                .map(|line| (file, line))
                .collect();
            (rows, line_counts[file] > limit)
        };
        let allowance = 2;
        for max_results in 1..=every_row.len() + 1 {
            let per_file = (0..line_counts.len())
                .map(|file| rows_of(file, allowance.min(max_results)))
                .collect();
            let mut searched_again = Vec::new();
            let mut peak = 0;
            let mut kept = Vec::new();
            let lines_past = aft_engine::test_bridge::search_misc::keep_path_ordered_batch(
                &mut kept,
                max_results,
                allowance.min(max_results),
                per_file,
                |file, need| {
                    searched_again.push((file, need));
                    rows_of(file, need)
                },
                |rows| peak = peak.max(rows),
            );
            let expected = &every_row[..max_results.min(every_row.len())];
            assert_eq!(kept, expected, "cap {max_results}");
            assert_eq!(
                lines_past,
                max_results < every_row.len(),
                "cap {max_results}"
            );
            // Only a file the cap needs more than two lines from is searched
            // again, for exactly the lines still needed.
            for &(file, need) in &searched_again {
                let before = every_row
                    .iter()
                    .filter(|(row_file, _)| *row_file < file)
                    .count();
                assert_eq!(need, max_results - before, "cap {max_results}");
                assert!(line_counts[file] > 2 && need > 2, "cap {max_results}");
            }
            assert!(
                peak <= max_results + 2 * line_counts.len(),
                "cap {max_results}"
            );
        }
    }

    #[test]
    fn line_spans_finds_every_requested_line_in_one_pass() {
        let content = b"a\nbb\r\nccc";
        let spans = line_spans(content, &[3, 1, 2, 9, 2]);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[&1], (0, 1));
        assert_eq!(spans[&2], (2, 5));
        assert_eq!(spans[&3], (6, 9));
        assert_eq!(windowed_line(&content[2..5], 1), "bb");
    }

    #[test]
    fn a_page_of_long_rows_reads_and_scans_its_file_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let file = root.join("wide.txt");
        let line = format!("{}needle{}\n", "x".repeat(600), "y".repeat(400));
        std::fs::write(&file, line.repeat(200)).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let req = serde_json::from_value(serde_json::json!({
            "id": "long-rows", "command": "grep", "pattern": "needle",
            "path": file, "max_results": 100,
        }))
        .unwrap();
        let response = handle_grep(&req, &ctx);
        assert!(response.success, "{:?}", response.data);
        assert_eq!(response.data["matches"].as_array().unwrap().len(), 100);
        let row = &response.data["matches"][0];
        assert_eq!(row["column"], 601);
        assert_eq!(row["match_text"], "needle");
        assert_eq!(
            row["line_text"],
            format!("{}… [line truncated]", "x".repeat(500))
        );
        assert_eq!(row["line_truncated"], true);
        let window = row["line_window"].as_str().unwrap();
        assert!(window.contains("needle"));
        assert!(window.chars().count() <= 519);
        assert!(response.data["text"]
            .as_str()
            .unwrap()
            .lines()
            .any(|line| line.strip_prefix("1: ") == Some(window)));
        let searched = PathBuf::from(response.data["matches"][0]["file"].as_str().unwrap());
        assert_eq!(
            work_probe::file_work(&searched),
            work_probe::FileWork {
                reads: 1,
                line_scans: 1
            }
        );
    }

    #[test]
    fn grep_keeps_the_truncated_prefix_when_the_window_reread_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().canonicalize().unwrap().join("vanishes.txt");
        std::fs::write(&file, format!("{}needle\n", "x".repeat(700))).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(file.parent().unwrap().to_path_buf()),
                ..Default::default()
            },
        );
        let req = serde_json::from_value(serde_json::json!({
            "id": "no-window", "command": "grep", "pattern": "needle", "path": file,
        }))
        .unwrap();
        AFTER_SEARCH.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || std::fs::remove_file(file).unwrap()));
        });
        let slot = crate::capture::Slot::new(1 << 20);
        let _capture = crate::capture::enter(Some(slot.clone()));
        let response = handle_grep(&req, &ctx);
        assert!(response.success, "{:?}", response.data);
        let row = &response.data["matches"][0];
        assert_eq!(row["column"], 701);
        assert_eq!(
            row["line_text"],
            format!("{}… [line truncated]", "x".repeat(500))
        );
        assert_eq!(response.data["lines_truncated"], 1);
        assert_eq!(row["line_truncated"], true);
        assert!(row.get("line_window").is_none());
        let facts = grep_facts(&slot);
        let hit = &facts.files[0].body["hits"][0];
        assert_eq!(hit["text"], row["line_text"]);
        assert!(hit.get("spans").is_none());
        assert_eq!(hit["spansIncomplete"], true);
        assert_eq!(hit["cut"], true);
    }

    #[test]
    fn grep_capture_rebases_multibyte_windows_without_more_file_work() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("wide.txt");
        std::fs::write(
            &file,
            format!("{}needle{}\n", "é".repeat(800), "中".repeat(700)),
        )
        .unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root),
                ..Default::default()
            },
        );
        let req = serde_json::from_value(serde_json::json!({
            "id":"grep-window-capture", "command":"grep", "path":file, "pattern":"needle",
        }))
        .unwrap();
        let mut baseline = handle_grep(&req, &ctx);
        assert!(baseline.success);
        let actual_file = Path::new(baseline.data["matches"][0]["file"].as_str().unwrap());
        let before = work_probe::file_work(actual_file);
        assert_eq!(
            before,
            work_probe::FileWork {
                reads: 1,
                line_scans: 1
            }
        );
        let slot = crate::capture::Slot::new(1 << 20);
        let _capture = crate::capture::enter(Some(slot.clone()));
        let mut captured = handle_grep(&req, &ctx);
        assert_eq!(
            work_probe::file_work(actual_file),
            work_probe::FileWork {
                reads: 2 * before.reads,
                line_scans: 2 * before.line_scans,
            }
        );
        for reply in [&mut baseline, &mut captured] {
            reply.data["search_ms"] = serde_json::json!(1.25);
        }
        assert_eq!(
            serde_json::to_vec(&baseline).unwrap(),
            serde_json::to_vec(&captured).unwrap()
        );
        let facts = grep_facts(&slot);
        let hit = &facts.files[0].body["hits"][0];
        let text = hit["text"].as_str().unwrap();
        assert_eq!(
            text,
            captured.data["matches"][0]["line_window"].as_str().unwrap()
        );
        assert!(text.starts_with('…'));
        assert_eq!(hit["spans"], serde_json::json!([[163, 169]]));
        assert_eq!(&text[163..169], "needle");
        assert!(hit.get("spansIncomplete").is_none());
        assert_eq!(hit["cut"], true);
    }

    #[test]
    fn grep_capture_orders_byte_store_and_line_cuts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("wide.txt");
        std::fs::write(&file, format!("needle{}\n", "é".repeat(700)).repeat(401)).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        work_probe::set_store_cap(&root, 400);
        let req = serde_json::from_value(serde_json::json!({
            "id":"grep-cuts-capture", "command":"grep", "path":file, "pattern":"needle", "max_results":400,
        })).unwrap();
        let slot = crate::capture::Slot::new(1 << 20);
        let _capture = crate::capture::enter(Some(slot.clone()));
        let reply = handle_grep(&req, &ctx);
        assert!(reply.success, "{reply:?}");
        let facts = grep_facts(&slot);
        assert_eq!(facts.cut_reasons, ["bytes", "store_cap", "line_clipped"]);
        assert!(!facts.complete);
        assert_eq!(facts.total_hits, 401);
        assert!(facts.shown_hits > 0 && facts.shown_hits < 400);
        assert_eq!(
            facts.files[0].body["hits"].as_array().unwrap().len(),
            facts.shown_hits
        );
    }

    #[test]
    fn grep_window_capture_does_not_change_the_aft_search_reply() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let line = format!("{}needle{}", "é".repeat(800), "中".repeat(700));
        std::fs::write(root.join("wide.txt"), format!("{line}\n")).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root),
                ..Default::default()
            },
        );
        ctx.update_config(|config| config.indexes.trigram = false);
        let req = serde_json::from_value(serde_json::json!({
            "id":"aft-search-window", "command":"aft_search", "pattern":"needle",
        }))
        .unwrap();
        let baseline = crate::commands::semantic_search::handle_semantic_search(&req, &ctx);
        assert!(baseline.success, "{baseline:?}");
        assert_eq!(baseline.data["result_count"], 1);
        assert_eq!(baseline.data["results"][0]["match_text"], "needle");
        assert!(baseline.data["text"]
            .as_str()
            .unwrap()
            .starts_with("wide.txt\n1: é"));
        let slot = crate::capture::Slot::new(1 << 20);
        let _capture = crate::capture::enter(Some(slot));
        let reply = crate::commands::semantic_search::handle_semantic_search(&req, &ctx);
        assert_eq!(
            serde_json::to_vec(&baseline).unwrap(),
            serde_json::to_vec(&reply).unwrap()
        );
    }

    #[test]
    fn grep_does_not_flag_a_short_line_that_ends_in_the_truncation_marker() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("literal.txt");
        let line = "a literal needle… [line truncated]";
        std::fs::write(&file, format!("{line}\n")).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root),
                ..Default::default()
            },
        );
        let req = serde_json::from_value(serde_json::json!({
            "id": "literal-marker", "command": "grep", "pattern": "needle", "path": file,
        }))
        .unwrap();
        let response = handle_grep(&req, &ctx);
        assert!(response.success, "{:?}", response.data);
        let row = &response.data["matches"][0];
        assert_eq!(row["line_text"], line);
        assert_eq!(response.data["lines_truncated"], 0);
        assert!(row.get("line_truncated").is_none());
        assert!(row.get("line_window").is_none());
    }

    #[test]
    fn streaming_row_windows_match_whole_file_lossy_windows() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("windows.txt");
        // Put UTF-8 and malformed sequences across the reader's chunk boundary.
        let mut bytes = vec![b'x'; (64 << 10) - 1];
        bytes.extend_from_slice("é中needle".as_bytes());
        bytes.extend_from_slice(&[0xf0, 0x90, b'a', 0xff]);
        bytes.extend_from_slice(&vec![b'y'; 2000]);
        bytes.extend_from_slice(b"\r\nshort\r\n");
        bytes.extend_from_slice(&vec![b'z'; 90_000]);
        bytes.extend_from_slice(&[0xe2, 0x82]);
        std::fs::write(&file, &bytes).unwrap();
        let spans = line_spans(&bytes, &[1, 2, 3]);
        for column in [1, 80, 81, 82, 500, 65_535, 67_500, 100_000] {
            let rows = (1..=3)
                .map(|line| GrepMatch::new(&file, line, column, String::new(), String::new()))
                .collect::<Vec<_>>();
            let refs = rows.iter().collect::<Vec<_>>();
            let windows = read_line_windows(&file, &refs).unwrap();
            for row in &rows {
                let (start, end) = spans[&row.line];
                assert_eq!(
                    windows[&row.line].text,
                    windowed_line(&bytes[start..end], column),
                    "line {} column {column}",
                    row.line
                );
            }
        }
    }

    #[test]
    fn count_phrases_use_singular_and_plural_forms() {
        assert_eq!(found_matches_phrase(1, 1), "Found 1 match in 1 file");
        assert_eq!(found_matches_phrase(2, 1), "Found 2 matches in 1 file");
        assert_eq!(found_matches_phrase(3, 2), "Found 3 matches across 2 files");
        assert_eq!(found_matches_phrase(0, 0), "Found 0 matches in 0 files");

        let mut one = grep_result(
            vec![grep_match("/project/a.rs", 1, "needle")],
            1,
            1,
            1,
            IndexStatus::Fallback,
            false,
        );
        one.files_read_directly = 1;
        assert_eq!(
            grep_tool_footer(&one, one.index_status),
            "Found 1 match in 1 file [index: fallback; searched 1 file directly]"
        );
        one.walk_bound = Some(WalkBound::FileLimit(1));
        assert_eq!(
            grep_tool_footer(&one, one.index_status),
            "Found 1 match in 1 file [index: fallback; incomplete: checked 1 file before the walk's 1-file limit]"
        );
        one.walk_bound = Some(WalkBound::TimeBudget);
        assert!(walk_coverage_note(&one)
            .expect("note")
            .starts_with("(checked 1 file (index not used);"));

        // A one-line summary and the folded counted-only rows use the
        // singular too.
        let matches = vec![grep_match("/project/a.rs", 1, "needle")];
        let files = group_by_file(&matches, &root());
        assert!(files_first_summary(&[0], &files, 1)
            .starts_with("1 line in 1 file matches; the first page shows 1."));

        let mut counted_matches: Vec<GrepMatch> = (0..8)
            .map(|index| grep_match(&format!("/project/d{index}/rec{index}.json"), 1, "needle"))
            .collect();
        counted_matches.push(grep_match("/project/logs/run.log", 1, "needle"));
        let mut files = group_by_file(&counted_matches, &root());
        for file in &mut files[..8] {
            file.kind.content = ContentKind::DataJson;
            file.kind.marker = Some(".json");
        }
        files[8].kind.content = ContentKind::Capture;
        files[8].kind.marker = Some(".log");
        let indexes: Vec<usize> = (0..files.len()).collect();
        let rows: Vec<_> = counted_entries(&indexes, &files, &root(), false)
            .into_iter()
            .map(|row| row.text)
            .collect();
        assert_eq!(rows.len(), COUNTED_ENTRIES_LISTED + 1, "{rows:?}");
        assert!(rows[0].ends_with(": 1 line (JSON data)"), "{rows:?}");
        assert_eq!(
            rows[COUNTED_ENTRIES_LISTED - 1],
            "+1 more JSON data file: 1 line; include **/*.json"
        );
        assert_eq!(
            rows[COUNTED_ENTRIES_LISTED],
            "+1 more log or command output file: 1 line; include **/*.log"
        );
    }

    #[test]
    fn include_targets_names_the_file_or_its_marker_only() {
        let root = Path::new("/project");
        let kind = |relative: &str| {
            crate::file_kind::classify(root, &root.join(relative), Some(b"".as_slice()))
        };
        let targets = |pattern: &str, relative: &str| {
            let name = relative.rsplit('/').next().unwrap();
            include_targets(&[pattern.to_string()], &kind(relative), name)
        };
        assert!(targets("bun.lock", "tools/bun.lock"));
        assert!(targets("**/bun.lock", "tools/bun.lock"));
        assert!(targets("*.log", "runs/app.log"));
        assert!(targets("**/*.{ts,log}", "runs/app.log"));
        assert!(targets("**/stdout", "runs/io/stdout"));
        assert!(targets("**/*stderr*", "runs/io/stderr"));
        assert!(targets(
            "research/x/receipts/*.stdout.txt",
            "research/x/receipts/bash-1.stdout.txt"
        ));
        assert!(targets("*.min.js", "vendor/highlight.min.js"));
        // Wildcards alone and broader extensions do not name the kind.
        assert!(!targets("**/*", "runs/app.log"));
        assert!(!targets("*.js", "vendor/highlight.min.js"));
        assert!(!targets("*.txt", "runs/stdout.txt"));
        // A kind decided by path shape has no marker: only `path` names it.
        assert!(!targets("**/*.ts", "src/generated/api.ts"));
    }

    #[test]
    fn files_first_summary_rolls_up_files_past_the_listed_ones() {
        let mut matches = vec![
            grep_match("/project/src/busy.rs", 1, "needle"),
            grep_match("/project/src/busy.rs", 2, "needle"),
        ];
        for index in 0..26 {
            let folder = if index < 20 { "pkg/a/deep" } else { "top" };
            matches.push(grep_match(
                &format!("/project/{folder}/file_{index}.rs"),
                1,
                "needle",
            ));
        }
        matches.push(grep_match("/project/README.md", 1, "needle"));
        let files = group_by_file(&matches, &root());
        let shown: Vec<usize> = (0..files.len()).collect();
        let summary = files_first_summary(&shown, &files, 40);
        let lines: Vec<&str> = summary.lines().collect();
        assert_eq!(
            lines[0],
            "29 lines in 28 files match; the first page shows 40. Lines per file:"
        );
        assert_eq!(lines[1], "src/busy.rs 2");
        assert_eq!(lines.len(), 1 + SUMMARY_FILES_LISTED + 1, "{summary}");
        // Files past the 25 listed roll up by their first two folders, and a
        // file at the top counts under `./`. Folder labels use the platform's
        // separator, so Windows prints `top\` and `.\`.
        let separator = std::path::MAIN_SEPARATOR_STR;
        assert_eq!(
            lines[lines.len() - 1],
            format!(
                "+3 more files (3 lines), files/lines per folder: top{separator} 2/2, .{separator} 1/1"
            )
        );
    }

    #[test]
    fn truncate_at_char_boundary_at_40_bytes_mid_em_dash() {
        let mut line = "x".repeat(38);
        line.push('—');
        line.push('z');
        assert_eq!(line.len(), 42);
        assert!(!line.is_char_boundary(40));
        let safe = crate::grep_executor::truncate_at_char_boundary(&line, 40);
        assert!(safe.is_char_boundary(safe.len()));
        assert_eq!(safe.len(), 38);
    }

    #[test]
    fn grep_groups_truncates_and_adds_footer() {
        let long_line = format!("{}xyz", "a".repeat(220));
        let result = grep_result(
            vec![
                grep_match(
                    "/project/crates/aft/src/commands/grep.rs",
                    14,
                    "pub fn handle_grep(req: &RawRequest, ctx: &AppContext) -> Response {",
                ),
                grep_match("/project/crates/aft/src/commands/grep.rs", 116, &long_line),
                grep_match(
                    "/project/crates/aft/src/main.rs",
                    116,
                    "        \"grep\" => aft::commands::grep::handle_grep(&req, ctx),",
                ),
            ],
            3,
            2,
            2,
            IndexStatus::Ready,
            false,
        );

        let text = format_grep_text(&result, &root());

        // Relative paths, no decorators, no match count in header
        assert!(text.contains("crates/aft/src/commands/grep.rs\n"));
        assert!(text
            .contains("14: pub fn handle_grep(req: &RawRequest, ctx: &AppContext) -> Response {"));
        // Long line truncated at 200 chars
        assert!(text.contains("116: aaaaaaa"));
        assert!(text.contains("…"));
        assert!(text.contains("crates/aft/src/main.rs\n"));
        // Ready path drops the [index] tag (absence == ready); wholesale-singular.
        assert!(text.ends_with("Found 3 match across 2 file"));
    }

    #[test]
    fn grep_caps_large_file_sections() {
        let matches = (1..=11)
            .map(|line| grep_match("/project/src/large.rs", line, &format!("line {line}")))
            .collect::<Vec<_>>();
        let result = grep_result(matches, 11, 1, 1, IndexStatus::Fallback, false);

        let text = format_grep_text(&result, &root());

        assert!(text.contains("src/large.rs\n"));
        assert!(text.contains("1: line 1"));
        assert!(text.contains("5: line 5"));
        assert!(!text.contains("6: line 6"));
        assert!(text.contains("... and 6 more matches"));
    }

    #[test]
    fn grep_line_cut_counts_characters_not_bytes() {
        let line = "é".repeat(GREP_MAX_LINE_CHARS + 100);
        let (printed, cut) = truncate_grep_line(&line);
        assert!(cut);
        assert_eq!(
            printed,
            format!(
                "{}{}",
                "é".repeat(GREP_MAX_LINE_CHARS),
                GREP_LINE_TRUNCATED_MARKER
            )
        );

        let exact = "é".repeat(GREP_MAX_LINE_CHARS);
        assert_eq!(truncate_grep_line(&exact), (exact.clone(), false));
    }

    #[test]
    fn grep_returns_zero_results_footer() {
        let result = grep_result(Vec::new(), 0, 0, 0, IndexStatus::Fallback, false);

        let text = format_grep_text(&result, &root());

        // Non-ready (fallback) keeps the index label as a completeness signal;
        // wholesale-singular phrasing.
        assert_eq!(text, "Found 0 match across 0 file [index: fallback]");
    }

    // Issue #33 regression: brace-aware include/exclude splitting at the Rust
    // boundary. Defends direct binary callers (bash rewrite, CLI users) and
    // hosts that pass a comma-separated string instead of an already-split
    // array of globs.
    #[test]
    fn split_preserves_single_brace_group() {
        assert_eq!(split_brace_aware("**/*.{ts,tsx}"), vec!["**/*.{ts,tsx}"]);
    }

    #[test]
    fn split_handles_top_level_commas_with_braces() {
        assert_eq!(
            split_brace_aware("**/*.{ts,tsx},**/*.{js,jsx}"),
            vec!["**/*.{ts,tsx}", "**/*.{js,jsx}"],
        );
    }

    #[test]
    fn split_preserves_commas_inside_character_classes() {
        assert_eq!(
            split_brace_aware("src/[],a].ts,!**/vendor/**"),
            vec!["src/[],a].ts", "!**/vendor/**"],
        );
    }

    #[test]
    fn split_strips_whitespace_around_top_level_separators() {
        assert_eq!(
            split_brace_aware("**/*.{ts,tsx}, **/*.{js,jsx}"),
            vec!["**/*.{ts,tsx}", "**/*.{js,jsx}"],
        );
    }

    #[test]
    fn split_handles_nested_braces() {
        assert_eq!(
            split_brace_aware("**/{a,{b,c},d}.ts"),
            vec!["**/{a,{b,c},d}.ts"],
        );
    }

    #[test]
    fn split_tolerates_unbalanced_brace_without_panic() {
        // Don't crash on malformed input; treat the unclosed brace as part
        // of the buffer and let the globset parser surface the real error.
        let result = split_brace_aware("**/*.{ts,tsx");
        assert_eq!(result, vec!["**/*.{ts,tsx"]);
    }

    #[test]
    fn split_returns_empty_for_blank_input() {
        assert!(split_brace_aware("").is_empty());
        assert!(split_brace_aware("   ").is_empty());
    }

    #[test]
    fn string_array_param_accepts_string_with_braces() {
        let params = serde_json::json!({"include": "**/*.{ts,tsx},**/*.{js,jsx}"});
        let result = string_array_param(&params, "include");
        assert_eq!(result, vec!["**/*.{ts,tsx}", "**/*.{js,jsx}"]);
    }

    #[test]
    fn string_array_param_accepts_array_input() {
        let params = serde_json::json!({"include": ["**/*.ts", "**/*.tsx"]});
        let result = string_array_param(&params, "include");
        assert_eq!(result, vec!["**/*.ts", "**/*.tsx"]);
    }

    #[test]
    fn string_array_param_normalizes_array_with_brace_strings() {
        let params = serde_json::json!({"include": ["**/*.{ts,tsx}", "*.json"]});
        let result = string_array_param(&params, "include");
        assert_eq!(result, vec!["**/*.{ts,tsx}", "*.json"]);
    }

    fn compiled_literal(pattern: &str) -> crate::pattern_compile::CompiledPattern {
        match crate::pattern_compile::compile(
            pattern,
            crate::pattern_compile::CompileOpts {
                literal: true,
                ..crate::pattern_compile::CompileOpts::default()
            },
        ) {
            crate::pattern_compile::CompileResult::Ok(compiled) => compiled,
            other => panic!("compile literal {pattern:?}: {other:?}"),
        }
    }

    fn grep_result_bytes(result: &GrepResult, project_root: &Path) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "text": format_grep_text(result, project_root),
            "matches": result.matches.iter().map(match_to_json).collect::<Vec<_>>(),
            "total_matches": result.total_matches,
            "files_searched": result.files_searched,
            "files_with_matches": result.files_with_matches,
            "index_status": result.index_status.as_str(),
            "truncated": result.truncated,
            "fully_degraded": result.fully_degraded,
            "engine_capped": result.engine_capped,
            "walk_truncated": result.walk_truncated,
            "skipped_foreign_mounts": result.skipped_foreign_mounts,
        }))
        .expect("serialize grep result projection")
    }

    #[test]
    fn precompiled_path_filters_preserve_indexed_grep_bytes() {
        let project = tempfile::tempdir().expect("tempdir");
        let files = [
            ("src/lib.rs", "pub fn needle_one() {}\n"),
            ("src/lib.ts", "export const needle_two = 2;\n"),
            ("src/ignored/generated.rs", "fn needle_ignored() {}\n"),
            ("tests/lib.rs", "#[test] fn needle_test() {}\n"),
            ("README.md", "needle docs\n"),
        ];
        for (relative, content) in files {
            let path = project.path().join(relative);
            std::fs::create_dir_all(path.parent().expect("fixture parent"))
                .expect("create fixture directory");
            std::fs::write(path, content).expect("write fixture");
        }

        let index =
            aft_engine::test_bridge::search_misc::search_index_fixture::build(project.path());
        let snapshot = index.snapshot();
        let cases = [
            (vec!["**/*.rs".to_string()], Vec::new(), 100),
            (
                vec!["**/*.{rs,ts}".to_string()],
                vec!["**/ignored/**".to_string()],
                100,
            ),
            (Vec::new(), vec!["tests/**".to_string()], 2),
            (vec!["**/*.md".to_string()], Vec::new(), 100),
        ];
        let pattern = compiled_literal("needle");

        for (include, exclude, max_results) in cases {
            let legacy = snapshot
                .search_grep(&pattern, &include, &exclude, project.path(), max_results)
                .unwrap();
            let filters = build_path_filters(&include, &exclude).expect("valid filters");
            let optimized = snapshot
                .search_grep_profiled_with_filters(
                    &pattern,
                    &filters,
                    project.path(),
                    max_results,
                    None,
                )
                .unwrap()
                .0;
            assert_eq!(
                grep_result_bytes(&optimized, project.path()),
                grep_result_bytes(&legacy, project.path()),
                "include={include:?} exclude={exclude:?} max_results={max_results}",
            );
        }
    }

    /// Manual release-mode probe for the request setup paid by indexed grep.
    ///
    /// The fixture models a warm 12k-file TypeScript repository and a no-hit
    /// query, a common interactive shape where index lookup is deliberately
    /// cheap and fixed per-request setup is a material share of latency.
    #[test]
    #[ignore = "manual release-mode indexed-grep performance probe"]
    fn grep_path_filter_reuse_perf_probe() {
        const FILES: usize = 12_000;
        const SAMPLES: usize = 9;
        const ITERATIONS: usize = 500;

        let project_root = PathBuf::from("/tmp/aft-grep-filter-perf-project");
        let mut index = crate::search_index::SearchIndex::new();
        for file_index in 0..FILES {
            index.index_file(
                &project_root.join(format!("src/pkg_{file_index:05}/lib.ts")),
                b"export const indexed_value = 'warm corpus';\n",
            );
        }
        let snapshot = index.snapshot();
        let pattern = compiled_literal("definitely_absent_grep_token_47");
        let include = vec!["**/*.{ts,tsx}".to_string()];
        let exclude = Vec::new();

        let legacy_once = || {
            let validated = build_path_filters(&include, &exclude).expect("valid filters");
            std::hint::black_box(&validated);
            let result = snapshot
                .search_grep(&pattern, &include, &exclude, &project_root, 100)
                .unwrap();
            std::hint::black_box(result.total_matches);
        };
        let optimized_once = || {
            let filters = build_path_filters(&include, &exclude).expect("valid filters");
            let result = snapshot
                .search_grep_profiled_with_filters(&pattern, &filters, &project_root, 100, None)
                .unwrap()
                .0;
            std::hint::black_box(result.total_matches);
        };

        let mut legacy_ns = Vec::with_capacity(SAMPLES);
        let mut optimized_ns = Vec::with_capacity(SAMPLES);
        for sample in 0..SAMPLES {
            let measure = |operation: &dyn Fn()| {
                let started = std::time::Instant::now();
                for _ in 0..ITERATIONS {
                    operation();
                }
                started.elapsed().as_nanos() / ITERATIONS as u128
            };
            if sample % 2 == 0 {
                legacy_ns.push(measure(&legacy_once));
                optimized_ns.push(measure(&optimized_once));
            } else {
                optimized_ns.push(measure(&optimized_once));
                legacy_ns.push(measure(&legacy_once));
            }
        }
        legacy_ns.sort_unstable();
        optimized_ns.sort_unstable();
        let legacy_median = legacy_ns[SAMPLES / 2];
        let optimized_median = optimized_ns[SAMPLES / 2];
        let speedup = legacy_median as f64 / optimized_median as f64;
        let saved_percent =
            100.0 * (legacy_median.saturating_sub(optimized_median)) as f64 / legacy_median as f64;

        eprintln!(
            "grep path-filter setup: files={FILES} samples={SAMPLES} iterations={ITERATIONS}"
        );
        eprintln!("legacy ns/op samples: {legacy_ns:?}");
        eprintln!("reused ns/op samples: {optimized_ns:?}");
        eprintln!(
            "median: legacy={legacy_median}ns reused={optimized_median}ns speedup={speedup:.2}x saved={saved_percent:.1}%"
        );
    }
}
