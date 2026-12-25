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
    // A single producer owns the opted-in byte budget, retaining a deterministic
    // prefix while still counting every match. Legacy searches keep their parallel path.
    let per_file: Vec<_> = if bounded || lang.is_hdl() {
        scope
            .files
            .iter()
            .map(|path| search(path, &mut budget))
            .collect()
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
    for (counted, total, matches, skipped) in per_file {
        files_searched += counted;
        total_matches += total;
        if total > 0 {
            files_with_matches += 1;
        }
        all_matches.extend(matches);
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
        "matches": all_matches,
        "total_matches": total_matches,
        "files_with_matches": files_with_matches,
        "files_searched": files_searched,
        "no_files_matched_scope": no_files_matched_scope,
        "scope_warnings": scope.scope_warnings,
        "complete": complete,
        "skipped_files": skipped_files,
    });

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

fn search_file_compiled(
    source: &str,
    file_path: &Path,
    pattern: &ast_grep_core::matcher::Pattern,
    lang: &AstGrepLang,
    context_lines: usize,
    budget: &mut MatchBudget,
) -> (usize, Vec<serde_json::Value>) {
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
) -> (usize, Vec<serde_json::Value>) {
    let source_lines: Vec<&str> = source.lines().collect();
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

            if let Some(remaining) = &mut budget.remaining {
                // The native result and its rendered row share this budget.
                // Escaping and capture previews can make either form larger.
                let rendered = crate::subc_format::format_ast_search_match(&result);
                let bytes = serde_json::to_vec(&result)
                    .expect("match is JSON")
                    .len()
                    .max(rendered.len());
                let lines = crate::tool_output::line_count(&rendered);
                if bytes > *remaining || lines > budget.remaining_lines {
                    *remaining = 0;
                    budget.cut = true;
                    return None;
                }
                *remaining -= bytes;
                budget.remaining_lines -= lines;
            }
            Some(result)
        })
        .collect();
    (total, matches)
}

#[cfg(test)]
thread_local! {
    /// Pattern compilations `handle_ast_search` did on this thread.
    static PATTERN_COMPILES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
