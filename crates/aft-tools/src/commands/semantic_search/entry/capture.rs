use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use serde_json::{json, Map, Value};

use super::super::NEAREST_NAME_SOURCE;
use crate::{capture, protocol::Response};

const EMPTY_DETAIL_BYTES: usize = br#"{"files":[]}"#.len();

// Rendering groups by file, but the response keeps rank order. Key snippets
// by rank so each response item keeps its own text after grouping.
#[derive(Default)]
struct Snippets {
    by_rank: HashMap<usize, RenderedSnippet>,
    whole_output: bool,
}

thread_local! {
    static SNIPPETS: RefCell<Option<Snippets>> = const { RefCell::new(None) };
}

pub(super) fn with_snippets<T>(enabled: bool, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Snippets>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SNIPPETS.replace(self.0.take());
        }
    }
    let _restore = Restore(SNIPPETS.replace(enabled.then(Snippets::default)));
    run()
}

#[derive(Default)]
pub(in crate::commands::semantic_search) struct RenderedSnippet {
    text: Option<String>,
    clipped: bool,
}

impl RenderedSnippet {
    pub(in crate::commands::semantic_search) fn push_line(&mut self, line: &str) {
        if let Some(text) = &mut self.text {
            text.push('\n');
            text.push_str(line);
        } else {
            self.text = Some(line.to_owned());
        }
    }

    pub(in crate::commands::semantic_search) fn mark_clipped(&mut self) {
        self.clipped = true;
    }
}

pub(in crate::commands::semantic_search) fn render_snippet(
    rank: usize,
    render: impl FnOnce(Option<&mut RenderedSnippet>) -> bool,
) -> bool {
    SNIPPETS.with_borrow_mut(|snippets| {
        render(
            snippets
                .as_mut()
                .map(|snippets| snippets.by_rank.entry(rank).or_default()),
        )
    })
}

/// A nearest-name reply can replace the ranked text with names and locations only.
pub(in crate::commands::semantic_search) fn discard_snippets() {
    SNIPPETS.with_borrow_mut(|snippets| {
        if let Some(snippets) = snippets {
            snippets.by_rank.clear();
            snippets.whole_output = false;
        }
    });
}

pub(in crate::commands::semantic_search) fn plain_ranked_reply(whole_output: bool) {
    SNIPPETS.with_borrow_mut(|snippets| {
        if let Some(snippets) = snippets {
            snippets.whole_output = whole_output;
        }
    });
}

pub struct SearchFacts {
    pub shown_results: usize,
    pub shown_files: usize,
    pub result_count: usize,
    pub file_count: usize,
    pub complete: bool,
    pub more_available: bool,
    pub engine_capped: bool,
    whole_output: bool,
    files: Files,
}

pub(super) fn finished(response: &Response, root: Option<&Path>, slot: &capture::Slot) {
    let root = root.unwrap_or_else(|| Path::new(""));
    slot.store_with("search", || {
        SNIPPETS
            .with_borrow(|snippets| {
                SearchFacts::from_rendered_response(
                    response,
                    root,
                    slot.detail_limit(),
                    snippets.as_ref(),
                )
            })
            .map(capture::Facts::Search)
    });
}

impl SearchFacts {
    pub fn from_response(response: &Response, root: &Path, limit: usize) -> Option<Self> {
        Self::from_rendered_response(response, root, limit, None)
    }

    fn from_rendered_response(
        response: &Response,
        root: &Path,
        limit: usize,
        snippets: Option<&Snippets>,
    ) -> Option<Self> {
        if !response.success {
            return None;
        }
        let data = &response.data;
        let rows = data["results"].as_array()?;
        let result_count = count(&data["result_count"])?;
        let shown_results = count(&data["rendered_results"]).unwrap_or(result_count);

        // The text renderer walks file groups, not a prefix of the ranks.
        // Borrow the finished rows here; only entries that fit the detail
        // budget will be retained in the capture slot.
        let mut group_index = HashMap::new();
        let mut groups: Vec<(&str, Vec<(usize, &Value)>)> = Vec::new();
        for (rank, row) in rows.iter().enumerate() {
            let path = row["file"].as_str()?;
            let index = *group_index.entry(path).or_insert_with(|| {
                groups.push((path, Vec::new()));
                groups.len() - 1
            });
            groups[index].1.push((rank, row));
        }

        let file_count = groups.len();
        let mut files = Files::default();
        let mut remaining = shown_results;
        let mut shown_files = 0;
        let mut budget_cut = false;
        for (path, group) in groups {
            if remaining == 0 {
                break;
            }
            let shown_here = remaining.min(group.len());
            remaining -= shown_here;
            shown_files += 1;

            if budget_cut {
                continue;
            }
            let Some(path) = capture::display_file_path(Path::new(path), root) else {
                continue;
            };
            // Only the first true text match becomes the file header. Nearest
            // names have line locations but are not matches in the renderer.
            let promoted = group.iter().position(|(_, row)| {
                row["location"] == "matching line" && row["source"] != NEAREST_NAME_SOURCE
            });
            let in_render_order = promoted.map(|index| group[index]).into_iter().chain(
                group
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, row)| (Some(i) != promoted).then_some(row)),
            );
            let mut file = json!({"path": path, "results": []});
            let mut file_bytes = bytes(&file) + usize::from(!files.items.is_empty());
            let file_results = file["results"].as_array_mut().unwrap();
            for (index, (rank, row)) in in_render_order.enumerate() {
                if index == shown_here {
                    break;
                }
                let result = result_entry(
                    row,
                    snippets.and_then(|snippets| snippets.by_rank.get(&rank)),
                );
                file_bytes += bytes(&result) + usize::from(index != 0);
                let omitted = shown_results - files.kept - index - 1;
                if EMPTY_DETAIL_BYTES + files.bytes + file_bytes + cut_bytes(omitted) > limit {
                    budget_cut = true;
                    break;
                }
                file_results.push(result);
            }
            if !budget_cut && !file_results.is_empty() {
                files.kept += file_results.len();
                files.bytes += file_bytes;
                files.items.push(file);
            }
        }

        Some(Self {
            shown_results,
            shown_files,
            result_count,
            file_count,
            complete: data["complete"] == true,
            more_available: data["more_available"] == true,
            engine_capped: data["engine_capped"] == true,
            whole_output: snippets.is_some_and(|snippets| snippets.whole_output)
                && data["complete"] == true
                && data["semantic_status"] == "ready"
                && data["more_available"] != true
                && data["engine_capped"] != true
                && data["fully_degraded"] != true
                && data["results_list_envelope"]["reason"].is_null()
                && [
                    "warnings",
                    "cache_unavailable_reason",
                    "semantic_notice",
                    "index_read_gap",
                ]
                .into_iter()
                .all(|key| data.get(key).is_none())
                && !capture::has_read_disclosures(response),
            files,
        })
    }

    /// Input that left the record has priority over the already bounded rows.
    /// Make room by removing whole files from the end of the renderer's walk.
    pub fn detail(self, mut body: Map<String, Value>, limit: usize) -> Option<Value> {
        body.insert("files".into(), json!([]));
        let base = bytes(&body);
        let mut files = self.files;
        loop {
            let omitted = self.shown_results - files.kept;
            if base + files.bytes + cut_bytes(omitted) <= limit {
                body.insert("files".into(), Value::Array(files.items));
                if omitted != 0 {
                    body.insert("truncated".into(), json!(true));
                    body.insert("omittedItems".into(), json!(omitted));
                } else if self.whole_output && !body.contains_key("recordOmitted") {
                    capture::fit_whole_output(&mut body, base + files.bytes, limit);
                }
                return Some(Value::Object(body));
            }
            files.pop()?;
        }
    }
}

fn count(value: &Value) -> Option<usize> {
    usize::try_from(value.as_u64()?).ok()
}

#[derive(Default)]
struct Files {
    items: Vec<Value>,
    kept: usize,
    // Encoded file objects and their commas, excluding the outer array brackets.
    bytes: usize,
}

impl Files {
    fn pop(&mut self) -> Option<()> {
        let file = self.items.pop()?;
        self.bytes -= bytes(&file) + usize::from(!self.items.is_empty());
        self.kept -= file["results"].as_array().unwrap().len();
        Some(())
    }
}

fn bytes(value: &impl serde::Serialize) -> usize {
    // These objects contain only strings, booleans and integers. Key order
    // does not change the byte count of their canonical JSON encoding.
    serde_json::to_vec(value).expect("search detail JSON").len()
}

fn cut_bytes(omitted: usize) -> usize {
    if omitted == 0 {
        0
    } else {
        br#","omittedItems":,"truncated":true"#.len() + omitted.ilog10() as usize + 1
    }
}

fn result_entry(row: &Value, rendered: Option<&RenderedSnippet>) -> Value {
    let mut result = Map::new();
    for field in ["name", "kind"] {
        if let Some(value) = row[field].as_str() {
            result.insert(field.into(), json!(value));
        }
    }
    let line = row["line"].as_u64();
    for (field, wire) in [("startLine", "start_line"), ("endLine", "end_line")] {
        if let Some(value) = row[wire].as_u64().or(line) {
            result.insert(field.into(), json!(value));
        }
    }
    let location = match row["location"].as_str() {
        Some("matching line") => "matching_line",
        Some("line range") => "line_range",
        _ if line.is_some() => "matching_line",
        _ => "file_summary",
    };
    result.insert("location".into(), json!(location));
    let source = row["source"].as_str();
    let evidence = if row["hybrid_boosted"] == true || source == Some("hybrid") {
        Some("both")
    } else {
        match source {
            Some("semantic") => Some("meaning"),
            Some("lexical" | "exact" | "anchored" | "literal" | "regex") => Some("words"),
            _ => None,
        }
    };
    if let Some(evidence) = evidence {
        result.insert("match".into(), json!(evidence));
    }
    if let Some(snippet) = rendered
        .and_then(|snippet| snippet.text.as_deref())
        .or_else(|| row["line_text"].as_str())
    {
        result.insert("snippet".into(), json!(snippet));
    }
    if rendered.is_some_and(|snippet| snippet.clipped) {
        result.insert("clipped".into(), json!(true));
    }
    Value::Object(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::semantic_search::{
        format_result_sections_counted, result_to_json, search_response, HybridResult,
        SearchResponseParts, TextualHits,
    };
    use crate::{protocol::RawRequest, symbols::SymbolKind};

    #[test]
    fn plain_ranked_count_fits_only_without_late_disclosures() {
        let mut data =
            json!({"results":[],"result_count":0,"complete":true,"semantic_status":"ready"});
        let slot = capture::Slot::new(1024);
        let root = Path::new(".");
        let detail = |data: &Value, limit| {
            with_snippets(true, || {
                plain_ranked_reply(true);
                finished(
                    &Response::success("search", data.clone()),
                    Some(root),
                    &slot,
                );
            });
            captured_facts(&slot).detail(Map::new(), limit).unwrap()
        };
        assert_eq!(detail(&data, 1024), json!({"files":[],"wholeOutput":true}));
        assert_eq!(detail(&data, EMPTY_DETAIL_BYTES), json!({"files":[]}));
        for (key, value) in [
            ("closed_paths_left_out", json!({"count":1})),
            (
                "skipped_files",
                json!([{"file":"a.rs","reason":"over byte budget"}]),
            ),
            ("semantic_status", json!("building")),
            ("results_list_envelope", json!({"reason":"cap"})),
        ] {
            let mut with_note = data.clone();
            with_note[key] = value;
            assert_eq!(detail(&with_note, 1024), json!({"files":[]}));
        }
        data["semantic_status"] = json!("off");
        assert_eq!(detail(&data, 1024), json!({"files":[]}));
    }

    #[cfg(windows)]
    #[test]
    fn file_path_projects_verbatim_files_and_keeps_native_outside_paths() {
        let root = Path::new(r"C:\work\project");
        assert_eq!(
            capture::display_file_path(Path::new(r"\\?\C:\work\project\src\lib.rs"), root)
                .as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            capture::display_file_path(Path::new(r"\\?\C:\work\other\src\lib.rs"), root).as_deref(),
            Some(r"C:\work\other\src\lib.rs")
        );
        assert_eq!(
            capture::display_file_path(Path::new(r"\\?\C:\work\project\..\secret.rs"), root),
            None
        );
    }

    fn row(
        root: &Path,
        file: &str,
        name: &str,
        kind: SymbolKind,
        source: &'static str,
    ) -> HybridResult {
        HybridResult {
            file: root.join(file),
            name: name.into(),
            kind,
            start_line: 2,
            end_line: 4,
            exported: false,
            score: 1.0,
            source,
            semantic_score: None,
            lexical_score: None,
            hybrid_boosted: false,
            exact: false,
            textual_evidence: false,
            document_place: None,
            fusion_score: 1.0,
            snippet: String::new(),
        }
    }

    fn render_page(
        root: &Path,
        results: &[HybridResult],
        text_budget: usize,
        more_available: bool,
        slot: Option<&capture::Slot>,
    ) -> Response {
        let request: RawRequest = serde_json::from_value(json!({
            "id": "search-walk", "command": "semantic_search", "query": "fixture"
        }))
        .unwrap();
        with_snippets(slot.is_some(), || {
            let (text, shown) = format_result_sections_counted(
                results,
                root,
                None,
                text_budget,
                TextualHits::Matches,
            );
            let response = search_response(
                &request,
                SearchResponseParts {
                    query: "fixture",
                    interpreted_as: "hybrid",
                    query_kind: "identifier",
                    semantic_status: "ready",
                    status: "ready",
                    complete: true,
                    text,
                    results: results.iter().map(result_to_json).collect(),
                    more_available,
                    engine_capped: false,
                    fully_degraded: false,
                    warnings: Vec::new(),
                    extras: Map::from_iter([("rendered_results".into(), json!(shown))]),
                },
            );
            if let Some(slot) = slot {
                finished(&response, Some(root), slot);
            }
            response
        })
    }

    fn captured_facts(slot: &capture::Slot) -> SearchFacts {
        let Some(capture::Facts::Search(facts)) = slot.take() else {
            panic!("expected captured search facts");
        };
        facts
    }

    #[test]
    fn capture_replays_ranked_renderer_walk_even_when_it_cuts_mid_file() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let mut symbol = row(root, "z.rs", "symbol_hit", SymbolKind::Function, "semantic");
        symbol.snippet = "line one\nline two".into();
        let summary = row(root, "a.rs", "about_a", SymbolKind::FileSummary, "semantic");
        let mut line = row(root, "z.rs", "z_match", SymbolKind::FileSummary, "exact");
        line.textual_evidence = true;
        line.hybrid_boosted = true;
        line.snippet = "first rendered line".into();
        let late_name = format!("late_symbol_{}", "x".repeat(200));
        let late = row(root, "z.rs", &late_name, SymbolKind::Function, "anchored");
        let results = vec![symbol, summary, line, late];
        let slot = capture::Slot::new(2048);

        let full = render_page(root, &results, 2048, false, Some(&slot));
        assert!(full.data.get("results_list_envelope").is_none());
        let full_facts = captured_facts(&slot);
        assert_eq!((full_facts.shown_results, full_facts.shown_files), (4, 2));
        assert_eq!((full_facts.result_count, full_facts.file_count), (4, 2));
        let full_detail = full_facts.detail(Map::new(), 2048).unwrap();
        let files = full_detail["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], "z.rs");
        assert_eq!(
            files[0]["results"],
            json!([
            {"name":"z_match","kind":"file_summary","startLine":3,"endLine":5,
                 "location":"matching_line","match":"both","snippet":"first rendered line"},
            {"name":"symbol_hit","kind":"function","startLine":3,"endLine":5,
                 "location":"line_range","match":"meaning","snippet":"line one\nline two"},
             {"name":late_name,"kind":"function","startLine":3,"endLine":5,
                  "location":"line_range","match":"words"},
            ])
        );
        assert_eq!(
            files[1],
            json!({"path":"a.rs", "results":[
             {"name":"about_a","kind":"file_summary","location":"file_summary",
                  "match":"meaning"},
            ]})
        );

        let cut = render_page(root, &results, 160, true, Some(&slot));
        let text = cut.data["text"].as_str().unwrap();
        assert!(text.contains("first rendered line\n  symbol_hit"), "{text}");
        assert!(text.contains("line one\n      line two"), "{text}");
        assert!(
            !text.contains("a.rs") && !text.contains("late_symbol"),
            "{text}"
        );
        assert_eq!(
            cut.data["results_list_envelope"]["total"],
            json!({"kind":"exact", "value":4})
        );
        let facts = captured_facts(&slot);
        assert_eq!(cut.data["rendered_results"], facts.shown_results);
        assert_eq!((facts.shown_results, facts.shown_files), (2, 1));
        let cut_detail = facts.detail(Map::new(), 2048).unwrap();
        assert_eq!(
            cut_detail,
            json!({"files":[{"path":"z.rs", "results":[
                files[0]["results"][0], files[0]["results"][1],
            ]}]})
        );
    }

    #[test]
    fn capture_keeps_only_snippet_lines_and_columns_that_the_renderer_accepted() {
        use super::super::super::snippet_bounds::{
            SNIPPET_LINE_MAX_CHARS, SNIPPET_LINE_TRUNCATED_MARKER,
        };

        let root = Path::new(".");
        let mut result = row(
            root,
            "fixture.rs",
            "fixture",
            SymbolKind::Function,
            "semantic",
        );
        let slot = capture::Slot::new(4096);
        let long_prefix = "é".repeat(SNIPPET_LINE_MAX_CHARS);
        for (snippet, budget, kept, omitted) in [
            (
                format!("{long_prefix}not printed"),
                4096,
                format!("{long_prefix}{SNIPPET_LINE_TRUNCATED_MARKER}"),
                "not printed",
            ),
            (
                format!("first line\n{}", "unseen payload ".repeat(12)),
                80,
                "first line".to_owned(),
                "unseen payload",
            ),
        ] {
            result.snippet = snippet;
            let rows = std::slice::from_ref(&result);
            let response = render_page(root, rows, budget, false, Some(&slot));
            assert_eq!(
                response.data,
                render_page(root, rows, budget, false, None).data
            );
            let text = response.data["text"].as_str().unwrap();
            assert!(text.contains(&format!("\n      {kept}")), "{text}");
            assert!(!text.contains(omitted), "{text}");
            assert!(response.data["results"][0]["snippet"]
                .as_str()
                .unwrap()
                .contains(omitted));

            let facts = captured_facts(&slot);
            assert_eq!(facts.shown_results, 1);
            let detail = facts.detail(Map::new(), slot.detail_limit()).unwrap();
            assert_eq!(detail["files"][0]["results"][0]["snippet"], kept);
            assert_eq!(detail["files"][0]["results"][0]["clipped"], true);
            assert!(detail.get("omittedItems").is_none());
        }
    }
}
