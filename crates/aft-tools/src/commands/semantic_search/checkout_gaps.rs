//! What an index-store semantic answer could not cover, and how the reply
//! names it.

use std::path::{Path, PathBuf};

use super::{
    callgraph_enrichment_json, project_relative_path, public_query, AppContext, HybridResult,
    IndexEffective, RawRequest, Response, SearchLaneStatus, SemanticResult,
};
use crate::grammar::{manifest_for_path, GrammarManifest};

impl SearchLaneStatus {
    /// The refusal when no lane is ready: `no_search_lanes_enabled` when both
    /// indexes are configured off, otherwise `search_lanes_unavailable`.
    pub(super) fn refusal(&self, req: &RawRequest, ctx: &AppContext) -> Option<Response> {
        if self.trigram.is_ready() || self.semantic.is_ready() {
            return None;
        }
        let both_off = self.trigram.effective == IndexEffective::Off
            && self.semantic.effective == IndexEffective::Off;
        let search = aft_base::host_tool_names::reply_tool_name("aft_search");
        let grep = ctx.tool_enabled("grep");
        let (code, message) = if ctx.root_too_broad() {
            (
                "no_search_lanes_enabled",
                format!(
                    "{search} indexing is off: root_too_broad. Open a project subdirectory{}.",
                    if grep {
                        ", or use grep with an explicit path"
                    } else {
                        ""
                    }
                ),
            )
        } else if both_off {
            (
                "no_search_lanes_enabled",
                if grep { "Search indexes are off. Use grep for exact matches, or ask the person to enable a search index." } else { "Search indexes are off. Ask the person to enable a search index." }.into(),
            )
        } else {
            (
                "search_lanes_unavailable",
                format!("{search} has no ready index lane."),
            )
        };
        let advice = if self.trigram.effective == IndexEffective::Building
            || self.semantic.effective == IndexEffective::Building
        {
            if grep {
                "\nRetry shortly or use grep."
            } else {
                "\nRetry shortly."
            }
        } else if both_off || self.trigram.disk_paused() || self.semantic.disk_paused() {
            ""
        } else if grep {
            "\nUse grep, or inspect the unavailable lane's configuration."
        } else {
            "\nInspect the unavailable lane's configuration."
        };
        let message = format!(
            "{message}\n{}{advice}",
            self.text(ctx, req.worker_session())
        );
        Some(Response::error_with_data(
            &req.id,
            code,
            message,
            serde_json::json!({
                "results": [],
                "lanes": self.lanes_json(),
                "omitted_lanes": self.omitted_lanes(),
                "enrichment": callgraph_enrichment_json(ctx),
            }),
        ))
    }
}

/// What an index-store semantic answer could not cover, named so an incomplete
/// answer says which files it is missing instead of looking complete.
pub(super) struct CheckoutSemanticGaps {
    /// Files excluded by grammar availability or parsing policy, with typed
    /// reasons. They are not waiting for a fill and are not fill failures.
    skipped: Vec<serde_json::Value>,
    /// Files whose current content has no vectors yet (awaiting a fill, or
    /// edited since the last one).
    pending: Vec<PathBuf>,
    battery_paused: bool,
    /// Terminal failures extracting a file's outline or embedding its chunks.
    failed: Vec<(PathBuf, String)>,
    /// The watcher could not vouch for membership, so the checkout was
    /// re-walked and vectors may lag the disk.
    unvouched: bool,
    /// The checkout view could not be read at all.
    unavailable: Option<String>,
    /// Why the data layer's last fill stopped, while files still wait for
    /// vectors; it is tried again later. Never set for a views-on answer.
    fill_failure: Option<String>,
    /// Files past `semantic.max_files` that no checkout has embedded: they
    /// are not waiting for a fill, and the search cannot find them.
    past_cap: usize,
}

/// The semantic lane's candidates from the data layer's meaning plane, and
/// what the answer could not cover: files still waiting for vectors while a
/// fill is under way, or the plane's store failing to read.
pub(super) fn data_meaning_search(
    meaning: &crate::commands::data_search::DataMeaning,
    query_vector: &[f32],
    fetch_limit: usize,
    include: &dyn Fn(&Path) -> bool,
) -> (Vec<SemanticResult>, Option<CheckoutSemanticGaps>) {
    super::folder_scope::note_denied(meaning);
    for path in &meaning.coverage().cloud_only {
        if include(path) {
            aft_base::cloud_files::note_omission(path);
        }
    }
    match crate::commands::data_search::MeaningIndex::Data(meaning).search_filtered(
        query_vector,
        fetch_limit,
        include,
    ) {
        Ok(results) => (
            results,
            (!meaning.complete()
                || !meaning.coverage().skipped_parses.is_empty()
                || meaning.coverage().past_cap > 0)
                .then(|| CheckoutSemanticGaps::from_data(meaning)),
        ),
        Err(error) => (
            Vec::new(),
            Some(CheckoutSemanticGaps::unavailable(error.to_string())),
        ),
    }
}

/// Whether `text` names the language of `grammar`: its name as a word, or a
/// file name or pattern with one of its extensions.
fn names_language(text: &str, grammar: &GrammarManifest) -> bool {
    let text = text.to_lowercase();
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .any(|word| {
            word.split('.').any(|part| {
                part == grammar.language
                    || (part == "verilog" && grammar.language == "systemverilog")
            }) || word
                .trim_end_matches('.')
                .rsplit_once('.')
                .is_some_and(|(_, extension)| grammar.extensions.iter().any(|e| e == extension))
        })
}

/// Whether a reply to `req` with `hits` says that meaning search did not cover
/// the file at `path`. Only files of languages with a downloaded grammar have
/// such gaps, and a caller who asked about another language has no use for them.
fn concerns_language_of(path: &Path, req: &RawRequest, hits: &[HybridResult]) -> bool {
    let Some(grammar) = manifest_for_path(path) else {
        return true;
    };
    let pattern = req.params.get("pattern").and_then(|value| value.as_str());
    names_language(public_query(req), grammar)
        || pattern.is_some_and(|pattern| names_language(pattern, grammar))
        || hits.iter().any(|hit| {
            manifest_for_path(&hit.file).is_some_and(|hit| hit.language == grammar.language)
        })
}

/// The `semantic:` status line at the end of a reply that has checkout gaps.
/// `None` means the reply keeps the line that says how the index is doing (for
/// example `semantic: ready`): there are no gaps, or `unrelated` says that they
/// all concern languages nobody asked about. Clears `unrelated` when the reply
/// also names passages that could not be embedded.
pub(super) fn lane_label(
    data: &serde_json::Map<String, serde_json::Value>,
    unrelated: &mut bool,
) -> Option<String> {
    let gap = data.get("semantic_gap")?;
    *unrelated &= gap.get("skipped_chunks").is_none();
    if *unrelated {
        return None;
    }
    Some(
        gap.get("unavailable")
            .and_then(serde_json::Value::as_str)
            .map(|reason| format!("semantic: unavailable: {reason}"))
            .unwrap_or_else(|| "semantic: partial (checkout coverage gaps)".to_string()),
    )
}

/// How many gap paths the response text names before summarizing the rest.
const CHECKOUT_SEMANTIC_GAP_NAMES: usize = 5;

impl CheckoutSemanticGaps {
    pub(super) fn status(&self) -> &'static str {
        if self.unavailable.is_some() {
            "unavailable"
        } else if self.pending.is_empty()
            && !self.skipped.iter().any(|gap| {
                matches!(
                    gap["state"].as_str(),
                    Some("not_downloaded" | "downloading" | "network_retry" | "storage_retry")
                )
            })
            && !self.unvouched
            && self.fill_failure.is_none()
        {
            "ready"
        } else {
            "refreshing"
        }
    }

    /// Pending work and recorded exclusions from data-layer semantic search.
    pub(super) fn from_data(meaning: &crate::commands::data_search::DataMeaning) -> Self {
        let mut gaps = Self::from_coverage(meaning.coverage());
        gaps.fill_failure = meaning.failure().map(str::to_string);
        gaps.battery_paused = meaning.battery_paused();
        gaps
    }

    fn from_coverage(coverage: &crate::data_layer::vectors::Coverage) -> Self {
        let reply = if coverage.skipped_parses.is_empty() {
            crate::data_layer::grammar::GapReply::default()
        } else {
            crate::data_layer::grammar::GapReply::capture()
        };
        Self {
            skipped: coverage
                .skipped_parses
                .iter()
                .filter_map(|(path, reason)| reply.value(reason, path))
                .collect(),
            pending: coverage.pending.clone(),
            failed: coverage.grammar_outline_failures().cloned().collect(),
            unvouched: false,
            unavailable: None,
            fill_failure: None,
            battery_paused: false,
            past_cap: coverage.past_cap,
        }
    }

    pub(super) fn unavailable(reason: String) -> Self {
        Self {
            skipped: Vec::new(),
            pending: Vec::new(),
            failed: Vec::new(),
            unvouched: false,
            unavailable: Some(reason),
            fill_failure: None,
            battery_paused: false,
            past_cap: 0,
        }
    }

    /// Adds the gaps to the reply. The structured gap counts every file; the
    /// text names a file of a language with a downloaded grammar only when the
    /// request or a hit concerns that language.
    ///
    /// Call it after every other step that can mark `extras` incomplete: it
    /// returns whether the reply is incomplete only because of files in
    /// languages that neither the request nor a hit concerns.
    pub(super) fn disclose(
        &self,
        ctx: &AppContext,
        req: &RawRequest,
        hits: &[HybridResult],
        text: &mut String,
        extras: &mut serde_json::Map<String, serde_json::Value>,
    ) -> bool {
        let project_root = &crate::grep_executor::project_root(ctx);
        let relative = |paths: &[PathBuf]| {
            paths
                .iter()
                .map(|path| {
                    project_relative_path(path, project_root)
                        .display()
                        .to_string()
                })
                .collect::<Vec<_>>()
        };
        let pending = relative(&self.pending);
        let failed_rows = |failed: Vec<&(PathBuf, String)>| {
            failed
                .into_iter()
                .take(crate::data_layer::surfaces::INDEX_GAP_PREVIEW)
                .map(|(path, reason)| {
                    let path = project_relative_path(path, project_root);
                    (path.display().to_string(), reason.clone())
                })
                .collect::<Vec<_>>()
        };
        let named = |label: &str, paths: &[String]| {
            let shown = paths
                .iter()
                .take(CHECKOUT_SEMANTIC_GAP_NAMES)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let more = paths.len().saturating_sub(CHECKOUT_SEMANTIC_GAP_NAMES);
            if more > 0 {
                format!(
                    "semantic: {} file(s) {label}: {shown} (+{more} more)",
                    paths.len()
                )
            } else {
                format!("semantic: {} file(s) {label}: {shown}", paths.len())
            }
        };
        let mut lines = Vec::new();
        let skipped_rows = |skipped: Vec<&serde_json::Value>| {
            skipped
                .into_iter()
                .take(crate::data_layer::surfaces::INDEX_GAP_PREVIEW)
                .map(|gap| {
                    let mut gap = gap.clone();
                    if let Some(path) = gap["path"].as_str() {
                        gap["path"] =
                            serde_json::json!(project_relative_path(Path::new(path), project_root));
                    }
                    gap
                })
                .collect::<Vec<_>>()
        };
        // Another checkout is searched without a call graph even when the
        // person's index is on, so there "the call-graph index is off" is false.
        let untrue = |gap: &serde_json::Value| {
            ctx.searches_pinned_checkout() && gap["code"] == "callgraph_off"
        };
        let mut named_skipped = self
            .skipped
            .iter()
            .filter(|gap| {
                let path = Path::new(gap["path"].as_str().unwrap_or_default());
                concerns_language_of(path, req, hits)
            })
            .collect::<Vec<_>>();
        // Files of a language someone asked about leave the answer partial
        // even when the text has no true reason to give for them.
        let mut unrelated = named_skipped.is_empty() && !extras.contains_key("complete");
        named_skipped.retain(|gap| !untrue(gap));
        let named_skipped_count = named_skipped.len();
        let named_skipped = skipped_rows(named_skipped);
        for gap in &named_skipped {
            lines.push(format!(
                "{}: {}",
                gap["path"].as_str().unwrap_or_default(),
                gap["message"].as_str().unwrap_or_default()
            ));
        }
        let preview = crate::data_layer::surfaces::parse_gap_preview(
            named_skipped.len(),
            named_skipped_count,
        );
        if let Some(trailer) = crate::subc_format::render_envelope_trailer(&preview) {
            lines.push(trailer);
        }
        if let Some(reason) = &self.unavailable {
            lines.push(format!("semantic: unavailable: {reason}"));
        }
        if !pending.is_empty() {
            lines.push(named("not yet embedded", &pending));
            if self.battery_paused {
                lines.push(aft_base::semantic_status::BATTERY_PAUSE_LINE.into());
            }
        }
        let named_failed = self
            .failed
            .iter()
            .filter(|(path, _)| concerns_language_of(path, req, hits))
            .collect::<Vec<_>>();
        let named_failed_count = named_failed.len();
        let named_failed = failed_rows(named_failed);
        for (path, reason) in &named_failed {
            lines.push(format!("{path}: {reason}"));
        }
        let preview =
            crate::data_layer::surfaces::parse_gap_preview(named_failed.len(), named_failed_count);
        if let Some(trailer) = crate::subc_format::render_envelope_trailer(&preview) {
            lines.push(trailer);
        }
        if self.unvouched {
            lines.push(
                "semantic: file membership was re-walked because changes may have been missed; vectors can lag the disk"
                    .to_string(),
            );
        }
        if let Some(error) = &self.fill_failure {
            lines.push(format!(
                "semantic: embedding the waiting files stopped and is retried later: {error}"
            ));
        }
        if self.past_cap > 0 {
            lines.push(format!(
                "Meaning search did not cover {} files. Use exact search to check those files.",
                self.past_cap
            ));
        }
        let skipped = skipped_rows(self.skipped.iter().collect());
        let preview =
            crate::data_layer::surfaces::parse_gap_preview(skipped.len(), self.skipped.len());
        let failed = failed_rows(self.failed.iter().collect());
        let failed_preview =
            crate::data_layer::surfaces::parse_gap_preview(failed.len(), self.failed.len());
        unrelated &= lines.is_empty();
        extras.insert("complete".into(), serde_json::json!(false));
        let mut gap = serde_json::json!({
            "pending": pending,
            "failed": failed.iter().map(|(path, _)| path).collect::<Vec<_>>(),
            "unvouched": self.unvouched,
            "unavailable": self.unavailable,
        });
        if !failed.is_empty() {
            gap["failed_files"] = serde_json::json!(failed
                .iter()
                .map(|(path, reason)| serde_json::json!({"path":path,"reason":reason}))
                .collect::<Vec<_>>());
            gap["failed_files_count"] = serde_json::json!(self.failed.len());
            gap["failed_files_omitted"] = serde_json::json!(self.failed.len() - failed.len());
            gap["failed_files_list"] = serde_json::json!(failed_preview);
        }
        if !skipped.is_empty() {
            gap["skipped_files"] = serde_json::json!(skipped);
            gap["skipped_files_count"] = serde_json::json!(self.skipped.len());
            let omitted =
                self.skipped.len() - gap["skipped_files"].as_array().expect("skip preview").len();
            gap["skipped_files_omitted"] = serde_json::json!(omitted);
            gap["skipped_files_list"] = serde_json::json!(preview);
        }
        if let Some(error) = &self.fill_failure {
            gap["fill_failure"] = serde_json::json!(error);
        }
        if self.past_cap > 0 {
            gap["past_cap"] = serde_json::json!(self.past_cap);
        }
        extras.insert("semantic_gap".into(), gap);
        for line in lines {
            text.push('\n');
            text.push_str(&line);
        }
        unrelated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(root: &Path) -> AppContext {
        crate::tools_test_support::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.to_path_buf()),
                ..Default::default()
            },
        )
    }

    fn hit(file: PathBuf) -> HybridResult {
        HybridResult {
            file,
            name: "render".into(),
            kind: crate::symbols::SymbolKind::Function,
            start_line: 0,
            end_line: 0,
            exported: false,
            score: 0.5,
            source: "lexical",
            semantic_score: None,
            lexical_score: Some(0.5),
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            document_place: None,
            fusion_score: 0.0,
            snippet: String::new(),
        }
    }

    fn says_partial(response: &Response) -> bool {
        crate::subc_format::format_response("search", response, false)
            .contains("Search status: partial/incomplete.")
    }

    #[test]
    fn other_reasons_keep_the_status_lines_of_unrelated_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ctx = context(&root);
        let req = RawRequest {
            id: "gaps".into(),
            command: "semantic_search".into(),
            session_id: None,
            lsp_hints: None,
            params: serde_json::json!({"query": "how does the Rust renderer value its frames"}),
        };
        let gaps = |pending: Vec<PathBuf>| CheckoutSemanticGaps {
            skipped: vec![serde_json::json!({"path": root.join("symbols.luau")})],
            pending,
            unavailable: None,
            ..CheckoutSemanticGaps::unavailable(String::new())
        };
        let unrelated = |gaps: CheckoutSemanticGaps, extras: &mut serde_json::Map<_, _>| {
            gaps.disclose(&ctx, &req, &[], &mut String::new(), extras)
        };
        assert!(unrelated(gaps(vec![]), &mut serde_json::Map::new()));
        assert!(!unrelated(
            gaps(vec![root.join("lib.rs")]),
            &mut serde_json::Map::new()
        ));
        let mut incomplete = serde_json::Map::new();
        incomplete.insert("complete".into(), false.into());
        assert!(!unrelated(gaps(vec![]), &mut incomplete));

        let mut extras = serde_json::Map::new();
        let mut only_unrelated = unrelated(gaps(vec![]), &mut extras);
        extras["semantic_gap"]["skipped_chunks"] = 1.into();
        assert!(lane_label(&extras, &mut only_unrelated).is_some());
        assert!(!only_unrelated);
    }

    #[test]
    fn a_reply_names_only_the_languages_a_question_or_a_hit_concerns() {
        const FAILED: &str = "outline failed";
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ctx = context(&root);
        let skipped = |file: &str, language: &str| {
            let message = format!("{language} was not covered");
            serde_json::json!({"code":"callgraph_off", "language":language, "path":root.join(file), "message":message})
        };
        let gaps = CheckoutSemanticGaps {
            skipped: vec![
                skipped("symbols.luau", "luau"),
                skipped("LICENSE.luau", "luau"),
                skipped("shaders/sky.hlsl", "hlsl"),
            ],
            failed: vec![(root.join("broken.v"), FAILED.into())],
            unavailable: None,
            ..CheckoutSemanticGaps::unavailable(String::new())
        };
        let disclosed = |params: serde_json::Value, hits: &[&str]| {
            let req = RawRequest {
                id: "gaps".into(),
                command: "semantic_search".into(),
                session_id: None,
                lsp_hints: None,
                params,
            };
            let hits: Vec<_> = hits.iter().map(|file| hit(root.join(file))).collect();
            let (mut text, mut extras) = (String::new(), serde_json::Map::new());
            let mut unrelated = gaps.disclose(&ctx, &req, &hits, &mut text, &mut extras);
            // The structured gap still counts every file.
            assert_eq!(extras["complete"], false);
            assert_eq!(extras["semantic_gap"]["skipped_files_count"], 3);
            assert_eq!(extras["semantic_gap"]["failed_files_count"], 1);
            let named = ["luau was", "hlsl was", FAILED].map(|line| text.contains(line));
            // Both status lines appear exactly when a gap is named.
            let label = lane_label(&extras, &mut unrelated);
            let shown = label.as_deref() == Some("semantic: partial (checkout coverage gaps)");
            assert_eq!(shown, named.contains(&true), "{label:?}");
            let mut response = Response::success("gaps", serde_json::Value::Object(extras));
            response.data["text"] = text.into();
            response.notices.search_gaps_unrelated = unrelated;
            assert_eq!(says_partial(&response), shown);
            // A reason found after the search is always reported.
            crate::response_finalize::attach_watcher_query_gap(
                &mut response,
                Some(crate::response_finalize::WatcherQueryGap::Pending),
            );
            assert!(says_partial(&response));
            named
        };
        let query = |query: &str| serde_json::json!({ "query": query });
        let rust = "how does the Rust renderer value its frames";
        assert_eq!(disclosed(query(rust), &["src/lib.rs"]), [false; 3]);
        assert_eq!(disclosed(query(rust), &["a.luau"]), [true, false, false]);
        for (asked, expected) in [
            ("where does Luau code load modules?", [true, false, false]),
            ("what is in symbols.luau.", [true, false, false]),
            ("the HLSL sky shader", [false, true, false]),
            (
                "which Verilog module drives the clock",
                [false, false, true],
            ),
            ("ports in *.sv files", [false, false, true]),
        ] {
            assert_eq!(disclosed(query(asked), &[]), expected, "{asked}");
        }
        let split = serde_json::json!({"query": rust, "pattern": r"sky\.hlsl"});
        assert_eq!(disclosed(split, &[]), [false, true, false]);
    }
}
