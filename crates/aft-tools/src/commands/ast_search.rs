//! Handler for the `ast_search` command: AST-aware pattern search using ast-grep.

use std::collections::HashMap;
use std::path::Path;

use ast_grep_core::tree_sitter::LanguageExt;
use ast_grep_core::{Doc, NodeMatch};

use crate::ast_grep_hints::{detect_compile_error_hint, detect_pattern_hint};
use crate::ast_grep_lang::AstGrepLang;
use crate::commands::ast_scope::collect_ast_files;
use crate::commands::ast_scope::language::{
    hdl_gap, hdl_timeout_gap, hdl_timeout_response, io_error, within_deadline, AstDocument,
    AstLanguage,
};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

/// Handle an `ast_search` request.
///
/// Params:
///   - `pattern` (string, required) — ast-grep pattern (e.g. `console.log($MSG)`)
///   - `lang` (string, required) — selects which language parser ast-grep should use for matching; accepted values are typescript, tsx, javascript, python, rust, go, c, cpp, cuda, metal, zig, csharp, solidity, scss, vue, json, java, ruby, kotlin, swift, php, lua, perl, pascal, r, groovy, objc, nix
///   - `paths` (string[], optional) — directories/files to search (default: project root)
///   - `globs` (string[], optional) — include/exclude glob filters; prefix `!` to exclude
///   - `context` (integer, optional) — lines of context around each match (default: 0)
///
/// Returns: `{ matches: [{ file, line, column, text, meta_variables, meta_variable_text?, context? }], total_matches, files_with_matches, files_searched, complete, skipped_files }`
///
/// `meta_variable_text` maps each non-empty `$$$` capture to its source text.
pub fn handle_ast_search(req: &RawRequest, ctx: &AppContext) -> Response {
    let pattern = match req.params.get("pattern").and_then(|v| v.as_str()) {
        Some(p) => p.to_string(),
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "ast_search: missing required param 'pattern'",
            );
        }
    };

    let lang_str = match req.params.get("lang").and_then(|v| v.as_str()) {
        Some(l) => l,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "ast_search: missing required param 'lang'",
            );
        }
    };

    let lang = match AstLanguage::from_str(lang_str) {
        Some(l) => l,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                format!(
                    "ast_search: unsupported language '{lang_str}'. Supported: typescript, tsx, javascript, python, rust, go, c, cpp, cuda, metal, zig, csharp, solidity, scss, vue, json, java, ruby, kotlin, swift, php, lua, perl, pascal, r, groovy, objc, nix, systemverilog"
                ),
            );
        }
    };

    let paths: Vec<String> = req
        .params
        .get("paths")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let globs: Vec<String> = req
        .params
        .get("globs")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let context_lines = req
        .params
        .get("context")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;

    // Validate the pattern before searching. ast-grep-core can panic (via unwrap) on
    // patterns that parse to multiple AST nodes (e.g. bare `catch` or `finally`
    // clauses). Release builds use panic="unwind", so catch_unwind is effective,
    // but returning an explicit pattern error gives callers a better signal.
    // The compiled pattern is kept and reused for every file below.
    #[cfg(test)]
    PATTERN_COMPILES.with(|count| count.set(count.get() + 1));
    let deadline = lang.deadline();
    let (hdl, compiled_pattern) = if let Some(linked) = lang.linked() {
        match linked.compile_pattern(&pattern) {
            Ok(compiled) => (None, compiled),
            Err(err) => {
                // Attach a hint when the pattern looks like a common mistake. The
                // hint helps less-capable agents recover from regex-shaped patterns
                // and language-specific shape gotchas.
                let mut message = format!("invalid AST pattern: {}", err);
                if let Some(hint) = detect_compile_error_hint(&pattern, linked) {
                    message.push_str("\n\n");
                    message.push_str(&hint);
                }
                return Response::error(&req.id, "invalid_pattern", message);
            }
        }
    } else {
        match within_deadline(deadline, || lang.compile_hdl(&req.id, ctx, &pattern)) {
            Ok(Ok((hdl, pattern))) => (Some(hdl), pattern),
            Ok(Err(response)) => return response,
            Err(_) => return hdl_timeout_response(&req.id),
        }
    };

    let config = ctx.config();
    let project_root = config
        .project_root
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    drop(config);

    let scope = match within_deadline(deadline, || {
        collect_ast_files(
            &req.id,
            req.session(),
            Some(req.session()),
            "ast_search",
            ctx,
            &project_root,
            &lang,
            &paths,
            &globs,
        )
    }) {
        Ok(Ok(scope)) => scope,
        Ok(Err(resp)) => return resp,
        Err(_) => return hdl_timeout_response(&req.id),
    };

    use rayon::prelude::*;
    let bounded = aft_net::secret::call_context::active();
    let mut budget = MatchBudget {
        remaining: bounded.then_some(crate::tool_output::LIST_BODY_BYTES),
        remaining_lines: crate::tool_output::LIST_BODY_LINES,
        cut: false,
    };
    let progress = crate::executor::current_job_cancellation();
    let search = |file_path: &std::path::PathBuf, budget: &mut MatchBudget| {
        if hdl.is_some() {
            let mut file_budget = *budget;
            let scan = || {
                crate::parser::downloaded::check_file_size(file_path)?;
                let source = crate::parser::read_source(file_path)
                    .map_err(|error| io_error(file_path, error))?;
                let document = lang.document(hdl.as_ref(), file_path, &source)?;
                Ok::<_, crate::error::AftError>(document.map(|document| {
                    let AstDocument::SystemVerilog(document) = document else {
                        unreachable!("HDL query")
                    };
                    let root = document.root();
                    collect_matches(
                        &source,
                        file_path,
                        crate::ast_grep_lang::systemverilog::find_matches(&root, &compiled_pattern),
                        context_lines,
                        &mut file_budget,
                    )
                }))
            };
            let outcome = within_deadline(deadline, scan);
            if let Some(progress) = &progress {
                progress.report_progress();
            }
            return match outcome {
                Ok(Ok(Some((total, matches)))) => {
                    *budget = file_budget;
                    (1, total, matches, None)
                }
                Ok(Ok(None)) => (0, 0, Vec::new(), None),
                Ok(Err(error)) => (0, 0, Vec::new(), Some(hdl_gap(file_path, &error))),
                Err(_) => (0, 0, Vec::new(), Some(hdl_timeout_gap(file_path))),
            };
        }
        let source = match crate::bounded_io::read_to_string(file_path) {
            Ok(s) => s,
            Err(err) => {
                return (
                    0usize,
                    0usize,
                    Vec::new(),
                    Some(serde_json::json!({
                        "file": file_path.display().to_string(),
                        "reason": format!("read_error: {err}"),
                    })),
                );
            }
        };
        let (total, matches) = search_file_compiled(
            &source,
            file_path,
            &compiled_pattern,
            lang.linked().expect("linked parser"),
            context_lines,
            budget,
        );
        if let Some(progress) = &progress {
            progress.report_progress();
        }
        (1usize, total, matches, None)
    };
    let judged = crate::context::confinement::judged_call();
    let per_file: Vec<FileMatches> = if lang.is_hdl() {
        scope
            .files
            .iter()
            .map(|path| search(path, &mut budget))
            .collect()
    } else if bounded {
        // Rayon's threads know nothing about the call they work for.
        let io_budget = crate::bounded_io::capture();
        let alloc_label = crate::alloc_trace::carry();
        let fence = crate::context::confinement::capture();
        let group = 2 * rayon::current_num_threads().max(1);
        search_in_groups(&scope.files, &mut budget, group, |path, budget| {
            let _alloc_label = alloc_label.enter();
            let _judged = crate::context::confinement::carry_judged_call(judged.clone());
            let _cancellation = progress
                .clone()
                .map(crate::executor::install_job_cancellation);
            crate::bounded_io::with_budget(io_budget.clone(), || {
                crate::context::confinement::inherit(fence.clone(), || search(path, budget))
            })
        })
    } else {
        scope
            .files
            .par_iter()
            .map_init(
                || crate::context::confinement::carry_judged_call(judged.clone()),
                |_judged, path| search(path, &mut MatchBudget::default()),
            )
            .collect()
    };

    let mut all_matches: Vec<serde_json::Value> = Vec::new();
    let mut skipped_files: Vec<serde_json::Value> = Vec::new();
    let mut files_searched: usize = 0;
    let mut files_with_matches: usize = 0;
    let mut total_matches = 0;
    for (counted, total, rows, skipped) in per_file {
        files_searched += counted;
        total_matches += total;
        if total > 0 {
            files_with_matches += 1;
        }
        all_matches.extend(rows.into_iter().map(|row| row.value));
        if let Some(skipped) = skipped {
            skipped_files.push(skipped);
        }
    }
    skipped_files.sort_by(|a, b| {
        let a_file = a.get("file").and_then(|v| v.as_str()).unwrap_or("");
        let b_file = b.get("file").and_then(|v| v.as_str()).unwrap_or("");
        a_file.cmp(b_file)
    });

    let shown = all_matches.len();
    let complete = skipped_files.is_empty() && !budget.cut;

    let no_files_matched_scope = scope.no_files_matched_scope
        || (lang.is_hdl() && files_searched == 0 && skipped_files.is_empty());
    let mut payload = serde_json::json!({
        "matches": [],
        "total_matches": total_matches,
        "files_with_matches": files_with_matches,
        "files_searched": files_searched,
        "no_files_matched_scope": no_files_matched_scope,
        "scope_warnings": scope.scope_warnings,
        "complete": complete,
        "skipped_files": skipped_files,
    });
    // Set outside `json!`, which copies the values it is given: a caller
    // without a budget can get a very long list.
    payload["matches"] = serde_json::Value::Array(all_matches);

    if budget.cut {
        payload["truncated"] = serde_json::json!(true);
        payload["matches_list_envelope"] =
            serde_json::to_value(crate::list_surfaces::ast_search_envelope(
                shown,
                total_matches,
                !payload["skipped_files"]
                    .as_array()
                    .is_some_and(|files| files.is_empty()),
            ))
            .expect("list envelope is JSON");
    }

    // When the search succeeded but matched zero AST nodes, attach a hint if
    // the pattern looks like a common mistake (regex syntax, language-specific
    // shape gotcha, today's Rust match-arm `|` trap, etc.). Agents reading
    // `total_matches: 0` as "no work to do" can now see why.
    if total_matches == 0 && !no_files_matched_scope {
        if let Some(hint) = lang
            .linked()
            .and_then(|lang| detect_pattern_hint(&pattern, lang))
        {
            payload["hint"] = serde_json::Value::String(hint);
        }
    }

    Response::success(&req.id, payload)
}

#[derive(Clone, Copy, Default)]
struct MatchBudget {
    remaining: Option<usize>,
    /// Rendered lines left beside `remaining` bytes; used only with them.
    remaining_lines: usize,
    cut: bool,
}

impl MatchBudget {
    /// Take one row from the budget. The first row that does not fit closes it
    /// for every later one, so the rows kept are always the first ones.
    fn charge(&mut self, bytes: usize, lines: usize) -> bool {
        let Some(remaining) = &mut self.remaining else {
            return true;
        };
        if bytes > *remaining || lines > self.remaining_lines {
            *remaining = 0;
            self.cut = true;
            return false;
        }
        *remaining -= bytes;
        self.remaining_lines -= lines;
        true
    }
}

/// One match, with what it takes from the budget (nothing without one).
struct MatchRow {
    value: serde_json::Value,
    bytes: usize,
    lines: usize,
}

/// Files searched (0 or 1), matches counted, rows kept, and why the file was
/// skipped.
type FileMatches = (usize, usize, Vec<MatchRow>, Option<serde_json::Value>);

/// Search `files` in parallel and answer as one search after the other would,
/// with all of them drawing on one `budget`.
///
/// A file in a group is searched with all the budget left before the group,
/// and its rows are charged afterwards in the order of the files. That search
/// can only keep too many rows, never too few, so a group is kept small. Once
/// the budget is closed, the files left are only counted, all at once.
fn search_in_groups(
    files: &[std::path::PathBuf],
    budget: &mut MatchBudget,
    group: usize,
    search: impl Fn(&std::path::PathBuf, &mut MatchBudget) -> FileMatches + Sync,
) -> Vec<FileMatches> {
    use rayon::prelude::*;

    let mut per_file = Vec::with_capacity(files.len());
    let mut rest = files;
    while !rest.is_empty() {
        let size = if budget.remaining == Some(0) {
            rest.len()
        } else {
            group.min(rest.len())
        };
        let (now, later) = rest.split_at(size);
        rest = later;
        let before = *budget;
        let found: Vec<(FileMatches, bool)> = now
            .par_iter()
            .map(|path| {
                let mut own = before;
                let found = search(path, &mut own);
                (found, own.cut)
            })
            .collect();
        for ((searched, total, mut rows, skipped), cut) in found {
            let kept = rows
                .iter()
                .take_while(|row| budget.charge(row.bytes, row.lines))
                .count();
            rows.truncate(kept);
            if cut {
                // A row too large for more than what is left now does not fit.
                budget.remaining = Some(0);
                budget.cut = true;
            }
            per_file.push((searched, total, rows, skipped));
        }
    }
    per_file
}

fn search_file_compiled(
    source: &str,
    file_path: &Path,
    pattern: &ast_grep_core::matcher::Pattern,
    lang: &AstGrepLang,
    context_lines: usize,
    budget: &mut MatchBudget,
) -> (usize, Vec<MatchRow>) {
    let ast_grep = lang.ast_grep(source);
    let root = ast_grep.root();
    collect_matches(
        source,
        file_path,
        root.find_all(pattern),
        context_lines,
        budget,
    )
}

fn collect_matches<'a, D: Doc + 'a>(
    source: &str,
    file_path: &Path,
    node_matches: impl Iterator<Item = NodeMatch<'a, D>>,
    context_lines: usize,
    budget: &mut MatchBudget,
) -> (usize, Vec<MatchRow>) {
    // Most files are only counted or have no match at all.
    let source_lines = std::cell::OnceCell::<Vec<&str>>::new();
    let file_str = file_path.display().to_string();

    let mut total = 0;
    let matches = node_matches
        .filter_map(|node_match| {
            total += 1;
            if budget.remaining == Some(0) {
                budget.cut = true;
                return None;
            }
            let start_pos = node_match.start_pos();
            let line_1based = start_pos.line() + 1;
            let column = start_pos.byte_point().1;
            let text = node_match.text().to_string();

            let env = node_match.get_env();
            let mut meta_vars: HashMap<String, serde_json::Value> = HashMap::new();
            // Source text of each `$$$` capture, from its first node to its
            // last, separators and line breaks included. The array in
            // `meta_variables` lists every matched node, punctuation included,
            // so joining it does not reproduce the source.
            let mut multi_capture_text: HashMap<String, serde_json::Value> = HashMap::new();
            for meta_var in env.get_matched_variables() {
                use ast_grep_core::meta_var::MetaVariable;
                match &meta_var {
                    MetaVariable::Capture(name, _) => {
                        if let Some(node) = env.get_match(name) {
                            meta_vars.insert(
                                format!("${}", name),
                                serde_json::Value::String(node.text().to_string()),
                            );
                        }
                    }
                    MetaVariable::MultiCapture(name) => {
                        let nodes = env.get_multiple_matches(name);
                        if let (Some(first), Some(last)) = (nodes.first(), nodes.last()) {
                            if let Some(text) = source.get(first.range().start..last.range().end) {
                                multi_capture_text.insert(
                                    format!("${}", name),
                                    serde_json::Value::String(text.to_string()),
                                );
                            }
                        }
                        let texts: Vec<serde_json::Value> = nodes
                            .iter()
                            .map(|n| serde_json::Value::String(n.text().to_string()))
                            .collect();
                        meta_vars.insert(format!("${}", name), serde_json::Value::Array(texts));
                    }
                    _ => {}
                }
            }

            let mut result = serde_json::json!({
                "file": file_str,
                "line": line_1based,
                "column": column,
                "text": text,
                "meta_variables": meta_vars,
            });
            if !multi_capture_text.is_empty() {
                result["meta_variable_text"] = serde_json::json!(multi_capture_text);
            }

            if context_lines > 0 {
                let source_lines = source_lines.get_or_init(|| {
                    #[cfg(test)]
                    LINE_TABLES.with(|count| count.set(count.get() + 1));
                    source.lines().collect()
                });
                let match_line_0 = start_pos.line();
                let end_line_0 = node_match.end_pos().line();
                let ctx_start = match_line_0.saturating_sub(context_lines);
                let ctx_end = (end_line_0 + context_lines + 1).min(source_lines.len());
                let context: Vec<serde_json::Value> = (ctx_start..ctx_end)
                    .map(|i| {
                        serde_json::json!({
                            "line": i + 1,
                            "text": source_lines[i],
                            "is_match": i >= match_line_0 && i <= end_line_0,
                        })
                    })
                    .collect();
                result["context"] = serde_json::Value::Array(context);
            }

            let (mut bytes, mut lines) = (0, 0);
            if budget.remaining.is_some() {
                // The native result and its rendered row share this budget.
                // Escaping and capture previews can make either form larger.
                let rendered = crate::subc_format::format_ast_search_match(&result);
                bytes = serde_json::to_vec(&result)
                    .expect("match is JSON")
                    .len()
                    .max(rendered.len());
                lines = crate::tool_output::line_count(&rendered);
                if !budget.charge(bytes, lines) {
                    return None;
                }
            }
            Some(MatchRow {
                value: result,
                bytes,
                lines,
            })
        })
        .collect();
    (total, matches)
}

#[cfg(test)]
thread_local! {
    /// Pattern compilations `handle_ast_search` did on this thread.
    static PATTERN_COMPILES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Files `collect_matches` split into lines on this thread.
    static LINE_TABLES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pattern is validated and searched with one compilation; the
    /// handler used to compile it a second time after the scope walk.
    #[test]
    fn ast_search_compiles_the_pattern_once() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        std::fs::write(root.join("a.ts"), "console.log(1);\nconsole.log(2);\n").unwrap();
        let config = crate::config::Config {
            project_root: Some(root.clone()),
            ..crate::config::Config::default()
        };
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        let request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "search",
            "command": "ast_search",
            "pattern": "console.log($X)",
            "lang": "typescript",
        }))
        .unwrap();
        let before = PATTERN_COMPILES.with(|count| count.get());
        let response = serde_json::to_value(handle_ast_search(&request, &ctx)).unwrap();
        assert_eq!(PATTERN_COMPILES.with(|count| count.get()) - before, 1);
        assert_eq!(response["total_matches"], 2, "{response}");
    }

    fn budget(bytes: usize, lines: usize) -> MatchBudget {
        MatchBudget {
            remaining: Some(bytes),
            remaining_lines: lines,
            cut: false,
        }
    }

    #[test]
    fn a_search_in_groups_answers_as_one_file_after_the_other() {
        let lang = AstLanguage::from_str("javascript").unwrap();
        let linked = lang.linked().unwrap();
        let pattern = linked.compile_pattern("log($$$ARGS)").unwrap();
        // Files without a match, with short rows, with rows over several
        // lines, and one row larger than most of the budgets below.
        let sources: HashMap<std::path::PathBuf, String> = (0..60)
            .map(|index| {
                let source = match index % 5 {
                    0 => "let quiet = 1;\n".to_string(),
                    4 if index == 34 => format!("log('{}');\n", "x".repeat(6_000)),
                    kind => format!("log({index}, a,\n  b);\nrun();\n").repeat(kind),
                };
                (format!("{index:03}.js").into(), source)
            })
            .collect();
        let mut files: Vec<_> = sources.keys().cloned().collect();
        files.sort();
        let threads = std::sync::Mutex::new(std::collections::HashSet::new());
        let search = |path: &std::path::PathBuf, budget: &mut MatchBudget| -> FileMatches {
            threads.lock().unwrap().insert(std::thread::current().id());
            let (total, rows) =
                search_file_compiled(&sources[path], path, &pattern, linked, 1, budget);
            let skipped = path
                .ends_with("007.js")
                .then(|| serde_json::json!({"file": "007.js"}));
            (1, total, rows, skipped)
        };
        let plain = |found: Vec<FileMatches>| {
            found
                .into_iter()
                .map(|(searched, total, rows, skipped)| {
                    let rows: Vec<_> = rows.into_iter().map(|row| row.value).collect();
                    (searched, total, rows, skipped)
                })
                .collect::<Vec<_>>()
        };
        for (bytes, lines) in [
            (0, 100),
            (1, 100),
            (500, 100),
            (4_000, 100),
            (4_000, 11),
            (20_000, 10_000),
            (1_000_000, 10_000),
        ] {
            let mut expected_budget = budget(bytes, lines);
            let expected = plain(
                files
                    .iter()
                    .map(|path| search(path, &mut expected_budget))
                    .collect(),
            );
            for group in [1, 2, 7, 60, 100] {
                let mut group_budget = budget(bytes, lines);
                let found = plain(search_in_groups(&files, &mut group_budget, group, search));
                assert_eq!(found, expected, "{bytes} bytes, {lines} lines, {group}");
                assert_eq!(group_budget.cut, expected_budget.cut);
                assert_eq!(group_budget.remaining, expected_budget.remaining);
            }
        }
        let own_thread = std::thread::current().id();
        assert!(
            threads
                .lock()
                .unwrap()
                .iter()
                .any(|thread| *thread != own_thread),
            "the groups are searched by the thread pool"
        );
    }

    #[test]
    fn a_file_is_split_into_lines_only_for_the_context_of_a_kept_row() {
        let lang = AstLanguage::from_str("javascript").unwrap();
        let linked = lang.linked().unwrap();
        let pattern = linked.compile_pattern("log($X)").unwrap();
        let tables = |source: &str, context, mut budget: MatchBudget| {
            let before = LINE_TABLES.with(|count| count.get());
            let (total, _) = search_file_compiled(
                source,
                Path::new("a.js"),
                &pattern,
                linked,
                context,
                &mut budget,
            );
            (total, LINE_TABLES.with(|count| count.get()) - before)
        };
        let source = "log(1);\nlog(2);\n";
        assert_eq!(tables(source, 0, MatchBudget::default()), (2, 0));
        assert_eq!(tables("let a = 1;\n", 5, MatchBudget::default()), (0, 0));
        assert_eq!(tables(source, 5, budget(0, 10)), (2, 0));
        assert_eq!(tables(source, 5, MatchBudget::default()), (2, 1));
    }

    /// Without a budget every match is returned. The reply is put together on
    /// the calling thread, which must hand the rows on instead of copying them.
    #[test]
    fn a_reply_without_a_budget_does_not_copy_its_matches() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let text = "x".repeat(8 * 1024);
        for index in 0..20 {
            std::fs::write(
                root.join(format!("{index}.js")),
                format!("console.log('{text}');\n").repeat(20),
            )
            .unwrap();
        }
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root),
                storage_dir: Some(temp.path().join("storage")),
                ..Default::default()
            },
        );
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id":"all", "command":"ast_search", "pattern":"console.log($X)", "lang":"javascript"
        }))
        .unwrap();
        let (response, bytes) =
            crate::test_allocations::count_bytes(|| handle_ast_search(&req, &ctx));
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["total_matches"], 400);
        let matches = response.data["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 400);
        let row_bytes: usize = matches
            .iter()
            .map(|row| row["text"].as_str().unwrap().len())
            .sum();
        assert!(row_bytes > 3_000_000);
        assert!(bytes < row_bytes, "{bytes} bytes for {row_bytes} of rows");
    }

    #[test]
    fn list_body_budget_ast_search_does_not_need_the_transport_backstop() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("large.js"), "console.log(1);\n".repeat(24_000)).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root),
                storage_dir: Some(temp.path().join("storage")),
                ..Default::default()
            },
        );
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id":"budget", "command":"ast_search", "pattern":"console.log($X)", "lang":"javascript"
        }))
        .unwrap();
        let _budget = aft_net::secret::call_context::enter(true);
        let response = handle_ast_search(&req, &ctx);
        assert!(response.success);
        let shown = response.data["matches"].as_array().unwrap().len();
        assert!(shown > 0 && shown < 24_000);
        assert_eq!(response.data["matches_list_envelope"]["shown"], shown);
        let mut text = crate::subc_format::format_response("ast_search", &response, false);
        assert!(text.len() < crate::tool_output::LIST_BODY_BYTES + 1024);
        crate::tool_output::cap(&ctx, "owner", "ast_search", &response, &mut text);
        assert!(!text.contains("[output cut at"));
        assert!(text.ends_with(&format!(
            "shown {shown} of 24000 results (budget) · narrow: paths, globs, pattern"
        )));
    }
}
