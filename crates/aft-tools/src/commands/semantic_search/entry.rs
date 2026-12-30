use super::*;
use aft_index::agent_pattern::{compile_agent_pattern, AgentPattern, PatternRefusal};

#[path = "entry/capture.rs"]
pub(crate) mod capture;

#[cfg(test)]
mod external_hook_tests;
#[cfg(test)]
mod outside_folder_tests;

pub fn handle_semantic_search(req: &RawRequest, ctx: &AppContext) -> Response {
    // Direct library callers do not have the binary's startup registration.
    crate::commands::register_external_search();
    let _read_deny = ctx.read_deny_guard();
    let _shares = ctx.network_share_guard(&req.id);
    // This search can also rerank in another repository, whose context
    // doesn't know this session's setting.
    let (started, setting) = (ctx.config(), ctx.read_deny_source());
    let _only_while = crate::context::confinement::read_deny::send_only_while(move || {
        setting().0 == started.sandbox.read_deny
    });
    if crate::context::confinement::read_deny::current().is_some()
        && req.params["path"]
            .as_str()
            .is_none_or(|path| path.trim().is_empty())
    {
        // An implicit search root needs the same check as a named path.
        if let Some(root) = ctx.config().project_root.as_deref() {
            if let Err(refusal) = crate::context::confinement::check_walk_root(&req.id, root) {
                return refusal;
            }
        }
    }
    // Every file of another checkout is checked against the access policy.
    // Build that policy once for the request, as grep and glob do.
    let slot = crate::capture::current();
    capture::with_snippets(slot.is_some(), || {
        let response = ctx.with_read_policy_snapshot(&req.id, || {
            crate::bounded_io::with_skip_disclosure(|| {
                crate::context::confinement::with_floor_disclosure(|| {
                    count_closed_files(req, ctx);
                    let response = handle_semantic_search_with_disclosure(req, ctx);
                    if response.data["unindexed_scan"]["walk_complete"] == false {
                        crate::context::confinement::note_incomplete_floor_walk();
                    }
                    response
                })
            })
        });
        if let Some(slot) = slot {
            capture::finished(&response, ctx.config().project_root.as_deref(), &slot);
        }
        response
    })
}

/// As in grep: the reply counts the files that AFT keeps closed and names only
/// one that the request itself names. A query never names a file.
fn count_closed_files(req: &RawRequest, ctx: &AppContext) {
    let Some(root) = ctx.config().project_root.clone() else {
        return;
    };
    let named = req.params["path"]
        .as_str()
        .map(|path| root.join(path))
        .into_iter()
        .collect();
    crate::context::confinement::set_floor_name_filter(&root, &Default::default(), named);
}

fn handle_semantic_search_with_disclosure(req: &RawRequest, ctx: &AppContext) -> Response {
    let _cost = telemetry::CostRequest::start(&req.id);
    let mut response = handle_semantic_search_with_disk_fallback(req, ctx, false, None);
    if let Some(reason) = ctx.cache_unavailable_reason() {
        let code = crate::root_cache::cache_status_code(&reason);
        response.data["cache_unavailable_reason"] = serde_json::json!(code);
        if let Some(output) = response.data["text"].as_str() {
            // A busy reason already starts with its code; do not repeat it.
            let line = if reason.starts_with(code) {
                reason.clone()
            } else {
                format!("{code}: {reason}")
            };
            response.data["text"] = serde_json::json!(format!("{line}\n\n{output}"));
        }
    }
    disclose_skipped_folders(req, ctx, &mut response);
    if response.success {
        crate::context::confinement::disclose_denied(&mut response.data);
    }
    response
}

pub(super) fn disclose_ranked_extras(
    rank: &EngineRanking,
    empty: bool,
    text: &mut String,
    extras: &mut serde_json::Map<String, serde_json::Value>,
) {
    // The ranked renderer adds names, kinds, ranges or evidence labels to
    // nonempty results that the page's match rows do not show verbatim.
    capture::plain_ranked_reply(
        empty
            && rank.not_found.is_none()
            && rank.confidence_line.is_none()
            && rank.missing_on_disk == 0
            && rank.rerank_note.is_none()
            && !rank.excluded_test_name_match,
    );
    disclose_missing_on_disk(rank.missing_on_disk, text, extras);
    disclose_rerank_note(&rank.rerank_note, text);
    disclose_anchored_admission(rank.anchored_admission, text, extras);
    disclose_excluded_test_match(rank.excluded_test_name_match, text);
    disclose_exact_gaps(&rank.exact_disclosures, text, extras);
    disclose_index_gaps(&rank.index_disclosures, text, extras);
}

pub(super) fn disclose_skipped_folders(
    req: &RawRequest,
    ctx: &AppContext,
    response: &mut Response,
) {
    disclose_skipped_folders_with(req, ctx, response, |scope| {
        std::fs::canonicalize(&scope).unwrap_or(scope)
    });
}

fn disclose_skipped_folders_with(
    req: &RawRequest,
    ctx: &AppContext,
    response: &mut Response,
    canonicalize: impl FnOnce(PathBuf) -> PathBuf,
) {
    // Index gaps are only reported on successful replies. A refusal should
    // not touch the filesystem when the request may already be out of time.
    if !response.success {
        return;
    }
    let Some(root) = ctx.config().project_root.clone() else {
        return;
    };
    let scope = req
        .params
        .get("path")
        .and_then(serde_json::Value::as_str)
        .map_or_else(|| root.clone(), |path| root.join(path));
    let scope = canonicalize(scope);
    crate::data_layer::surfaces::disclose_index_gaps(ctx, &[scope], response);
}

pub(crate) struct SearchInput<'a> {
    pub(crate) query: &'a str,
    pub(crate) pattern: Option<(&'a str, AgentPattern)>,
}

impl<'a> SearchInput<'a> {
    pub(crate) fn parse(req: &'a RawRequest) -> Result<Self, Response> {
        let query = req.params["query"].as_str().unwrap_or_default();
        let pattern = pattern_param(req)?;
        if query.trim().is_empty() && pattern.is_none() {
            return Err(Response::error(
                &req.id,
                "invalid_request",
                if req.params.get("pattern").is_some() {
                    "at least one of query or pattern must be non-empty"
                } else {
                    "query must be non-empty"
                },
            ));
        }
        Ok(Self { query, pattern })
    }
}

// Compile with grep's case-sensitive default and share its refusals.
fn pattern_param(req: &RawRequest) -> Result<Option<(&str, AgentPattern)>, Response> {
    let pattern = match req.params.get("pattern") {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(serde_json::Value::String(pattern)) => pattern,
        Some(_) => {
            return Err(Response::error(
                &req.id,
                "invalid_request",
                "pattern must be a string",
            ));
        }
    };
    if pattern.trim().is_empty() {
        return Ok(None);
    }
    match compile_agent_pattern(pattern, CompileOpts::default()) {
        Ok(compiled) => Ok(Some((pattern, compiled))),
        Err(PatternRefusal::Invalid(message)) => Err(Response::error_with_data(
            &req.id,
            "invalid_pattern",
            message,
            serde_json::json!({ "pattern": pattern }),
        )),
        Err(PatternRefusal::Unsupported(feature)) => Err(Response::error_with_data(
            &req.id,
            "unsupported_pattern",
            super::reply_hints::unsupported_regex(&feature),
            serde_json::json!({ "pattern": pattern, "feature": feature }),
        )),
    }
}

pub(super) fn disclose_pattern(
    mut response: Response,
    original: &str,
    pattern: &AgentPattern,
) -> Response {
    if response.success && pattern.repair.is_some() {
        response.data["pattern"] = serde_json::json!(original);
        crate::commands::grep::disclose_pattern_repair(&mut response.data, pattern.repair.as_ref());
    }
    response
}

pub(super) fn grep_search_pattern(
    query: &str,
    mode: SearchMode,
    explicit: Option<&pattern_compile::CompiledPattern>,
) -> CompileResult {
    if let Some(compiled) = explicit {
        return CompileResult::Ok(compiled.clone());
    }
    pattern_compile::compile(
        query,
        CompileOpts {
            literal: mode == SearchMode::Literal,
            ..CompileOpts::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_search_does_not_resolve_gap_scope_after_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(dir.path().to_path_buf()),
                storage_dir: Some(dir.path().join("storage")),
                ..Default::default()
            },
        );
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "gap-disclosure-test",
            "command": "semantic_search",
            "query": "needle",
        }))
        .unwrap();
        let mut response = Response::error(&req.id, "search_lanes_unavailable", "No ready lane");
        let _budget =
            crate::bounded_io::enter(Some(crate::bounded_io::Budget::after(Duration::ZERO)));

        disclose_skipped_folders_with(&req, &ctx, &mut response, |_| {
            panic!("a search refusal must not canonicalize the gap scope")
        });
        assert_eq!(response.data["code"], "search_lanes_unavailable");
    }
}
