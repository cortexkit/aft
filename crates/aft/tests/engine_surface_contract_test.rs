use std::collections::HashSet;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{json, Value};

use aft::commands::semantic_search::{blocks, evidence_descriptor, paging, plan_table, scoring};

use blocks::{BlockBuilder, CanonicalLane, CanonicalListKey, LaneCandidate};
use evidence_descriptor::EvidenceDescriptor;
use paging::{parse_public_page_request, serve_public_page};
use plan_table::{PlanTable, SearchLaneKind, SearchShape};
use scoring::ScoringPolicy;

#[derive(Debug, Deserialize)]
struct Fixture {
    schema: u32,
    offset_cases: Vec<OffsetCase>,
    invalid_offsets: Vec<Value>,
    invalid_top_k: Value,
    allowed_surface_runtime_edits: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct OffsetCase {
    offset: usize,
    top_k: usize,
    #[serde(default)]
    expected_first: Option<String>,
    #[serde(default)]
    expected_last: Option<String>,
    #[serde(default)]
    expected_empty: bool,
}

fn fixture() -> Fixture {
    serde_json::from_str(include_str!(
        "../../../benchmarks/aft-search/engine-fixtures/surface/cases.json"
    ))
    .expect("surface fixture must be valid JSON")
}

fn policy() -> ScoringPolicy {
    ScoringPolicy::from_plan_table(&PlanTable::running_table(), SearchShape::NaturalLanguage)
        .expect("running natural-language scoring policy")
}

fn backend() -> BlockBuilder {
    let candidates = (0..3200)
        .map(|position| {
            LaneCandidate::non_exact(
                format!("result-{position:04}.rs"),
                None,
                EvidenceDescriptor::for_non_exact(true, false),
                1.0 - position as f32 / 10_000.0,
                false,
            )
        })
        .collect();
    let lane =
        CanonicalLane::new(SearchLaneKind::Semantic, candidates).expect("canonical surface lane");
    BlockBuilder::new(
        CanonicalListKey {
            project_root: PathBuf::from("/virtual/surface-project"),
            snapshot_generation: "surface-generation".to_string(),
            normalized_query: "paged query".to_string(),
            include_tests: false,
            search_folder: None,
            split: None,
        },
        policy(),
        vec![lane],
    )
    .expect("surface backend")
}

fn workspace_root() -> PathBuf {
    crate::test_helpers::manifest_dir()
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

#[test]
fn agent_surface_offsets_match_direct_backend_pages_without_clamping() {
    let fixture = fixture();
    assert_eq!(fixture.schema, 1);
    let backend = backend();

    for case in fixture.offset_cases {
        let request = parse_public_page_request(&json!({
            "offset": case.offset,
            "topK": case.top_k,
        }))
        .expect("public surface request");
        assert_eq!(request.offset(), case.offset);
        assert_eq!(request.top_k(), case.top_k);
        let page = serve_public_page(&backend, request).expect("direct backend page");
        let paths = page
            .reply
            .page
            .iter()
            .map(|entry| entry.result.path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        if case.expected_empty {
            assert!(
                paths.is_empty(),
                "large offsets must not be clamped to page zero"
            );
        } else {
            assert_eq!(paths.first(), case.expected_first.as_ref());
            assert_eq!(paths.last(), case.expected_last.as_ref());
        }
    }
}

#[test]
fn every_agent_surface_preserves_boundary_rejections() {
    let fixture = fixture();
    for offset in fixture.invalid_offsets {
        let error = parse_public_page_request(&json!({ "offset": offset, "topK": 10 }))
            .expect_err("invalid offset must be rejected");
        assert_eq!(error.code(), "invalid_request");
        assert_eq!(error.field(), "offset");
        assert!(error.to_string().contains("MAX_OFFSET"));
    }
    let error = parse_public_page_request(&json!({
        "offset": 0,
        "topK": fixture.invalid_top_k,
    }))
    .expect_err("existing topK bound must be retained");
    assert_eq!(error.code(), "invalid_request");
    assert_eq!(error.field(), "topK");
    assert!(error.to_string().contains("MAX_TOP_K"));
}

#[test]
fn surface_audit_locks_the_only_request_schema_change_and_runtime_hooks() {
    let fixture = fixture();
    assert_eq!(
        fixture.allowed_surface_runtime_edits,
        [
            "offset request forwarding",
            "per-session continuity map keyed by project root, normalized query, includeTests, and topK",
            "one-line generation-change disclosure",
        ]
    );

    let root = workspace_root();
    let pi = std::fs::read_to_string(root.join("packages/pi-plugin/src/tools/semantic.ts"))
        .expect("Pi semantic surface");
    let opencode =
        std::fs::read_to_string(root.join("packages/opencode-plugin/src/tools/semantic.ts"))
            .expect("OpenCode semantic surface");
    assert!(pi.contains("if (params.offset !== undefined) req.offset = params.offset;"));
    assert!(opencode.contains("if (offset !== undefined) rawArgs.offset = offset;"));
    for source in [&pi, &opencode] {
        assert!(
            source.contains("type SearchContinuityBySession = Map<string, Map<string, string>>")
        );
        assert!(source.contains("previous !== undefined && previous !== generation"));
        assert!(source.contains("GENERATION_CHANGED_DISCLOSURE"));
        assert!(!source.contains("continuation_token"));
        assert!(!source.contains("snapshot_generation.split"));
        assert!(!source.contains("parseInt(snapshot_generation"));
    }

    let artifact: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("crates/aft-subc/src/subc_tool_schemas.json"))
            .expect("generated tool schema artifact"),
    )
    .expect("generated tool schema JSON");
    let search = &artifact["search"];
    let properties = search["properties"]
        .as_object()
        .expect("search schema properties");
    // `pattern` joined the request schema with split-query search: a regex
    // ranked beside (or instead of) `query`.
    assert_eq!(
        properties.keys().cloned().collect::<HashSet<_>>(),
        ["query", "pattern", "topK", "offset", "includeTests", "path"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    assert_eq!(properties["offset"]["minimum"], 0);
    assert_eq!(properties["offset"]["maximum"], 100000);
    assert_eq!(properties["topK"]["minimum"], 1);
    assert_eq!(properties["topK"]["maximum"], 50);
    assert!(properties["path"]["description"]
        .as_str()
        .is_some_and(|description| description.contains("limits all results to that folder")));
    assert_eq!(
        search["description"]
            .as_str()
            .expect("search description")
            .matches("Use `offset`")
            .count(),
        1
    );
}
