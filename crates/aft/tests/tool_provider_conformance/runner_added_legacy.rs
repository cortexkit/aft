//! Legacy replies for the tools runners serve since runner sessions stopped
//! applying `disabled_tools`. The pre-flip oracle in
//! `tool_provider_legacy_replies.json` never recorded them, so they live in
//! that file's separate `runner_added` section with their own provenance.

use super::*;

/// Capture, or re-check, the `runner_added` rows. The replies come from the
/// legacy rendering path: a plain route without the `tool-result/v1` consumer
/// declaration, the same route the legacy-reply cases compare against. A run
/// on an existing section must reproduce every row byte for byte; delete the
/// section first to capture it anew.
///
/// Run with `RUNNER_ADDED_SOURCE_COMMIT=<commit of the build>`, and
/// `RUNNER_ADDED_OUTPUT=<path>` to write the result somewhere other than the
/// fixture itself: `cargo test --features test-hooks -p agent-file-tools
/// --test rest -- capture_runner_added_legacy_replies --ignored`.
#[tokio::test]
#[ignore = "captures legacy replies for runner-added tools into the fixture"]
async fn capture_runner_added_legacy_replies() {
    let source_commit =
        std::env::var("RUNNER_ADDED_SOURCE_COMMIT").expect("set RUNNER_ADDED_SOURCE_COMMIT");
    let mut fixtures = legacy_fixtures();
    let mut presets = serde_json::Map::new();
    for preset in ["head", "worker", "reader"] {
        let subject = Subject::new(Some(preset));
        let root = tempfile::tempdir().unwrap();
        let process = subject.spawn(root.path()).await.unwrap();
        let route = subject
            .route(&process, &subject.plain_stamp())
            .await
            .unwrap();
        let project = root.path().join("project").to_string_lossy().into_owned();
        let mut rows = Vec::new();
        for (name, arguments) in subject.tool_result_v1_calls() {
            if !RUNNER_ADDED_TOOLS.contains(&name.as_str()) {
                continue;
            }
            let frame = route
                .terminal(
                    json!({"op":"tool.call", "preset":preset, "name":name, "arguments":arguments}),
                )
                .await;
            assert_eq!(frame.header.ty, FrameType::Response, "{preset}/{name}");
            let wire_body = String::from_utf8(frame.body)
                .unwrap()
                .replace(&project, "{PROJECT}");
            let reply: Value = serde_json::from_str(&wire_body).unwrap();
            rows.push(
                json!({"tool":name, "arguments":arguments, "reply":reply, "wire_body":wire_body}),
            );
        }
        presets.insert(preset.into(), Value::Array(rows));
    }
    let existing = &fixtures["runner_added"]["presets"];
    if !existing.is_null() {
        assert_eq!(
            existing,
            &Value::Object(presets),
            "a re-capture must reproduce the pinned runner-added replies"
        );
        println!("Runner-added legacy replies reproduced byte for byte");
        return;
    }
    fixtures["runner_added"] = json!({
        "source_commit": source_commit,
        "source_description": "captured from the legacy rendering path (a route without the tool-result/v1 consumer declaration) of this branch's build, after runner sessions stopped applying disabled_tools; not from the live tool-result/v1 path and not from the pre-flip binary",
        "tools": RUNNER_ADDED_TOOLS,
        "binary_sha256": format!("{:x}", Sha256::digest(std::fs::read(aft_binary::aft_binary()).unwrap())),
        "normalization": "only the disposable project root is replaced with {PROJECT}",
        "presets": presets,
    });
    std::fs::write(
        std::env::var_os("RUNNER_ADDED_OUTPUT").map_or_else(legacy_fixtures_path, Into::into),
        format!("{}\n", serde_json::to_string_pretty(&fixtures).unwrap()),
    )
    .unwrap();
    println!("Captured runner-added legacy replies from {source_commit}");
}
