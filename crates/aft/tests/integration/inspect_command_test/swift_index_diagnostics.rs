use super::*;
use aft::lsp::manager::PullFileOutcome;
use lsp_types::request::HoverRequest;
use lsp_types::{
    FileChangeType, HoverParams, Position, TextDocumentIdentifier, TextDocumentPositionParams,
};

const PRIVATE_ERROR: &str = "'homeDirectory' is inaccessible due to 'private' protection level";
const TEST_SOURCE: &str = "Tests/LibraryTests/LibraryTests.swift";

fn swift_package(root: &Path) -> PathBuf {
    write_file(
        root,
        "Package.swift",
        "// swift-tools-version: 5.9\nimport PackageDescription\n\
         let package = Package(name: \"Example\", targets: [\n\
         .target(name: \"Library\"), .testTarget(name: \"LibraryTests\", dependencies: [\"Library\"])])\n",
    );
    write_file(
        root,
        "Sources/Library/Library.swift",
        "private func homeDirectory() -> String { \"/home\" }\n",
    );
    let file = write_file(
        root,
        TEST_SOURCE,
        "@testable import Library\nlet home = homeDirectory()\n",
    );
    crate::helpers::canonicalize_like_product(&file)
}

fn use_fake_sourcekit(ctx: &AppContext) {
    let mut lsp = ctx.lsp();
    lsp.override_binary(ServerKind::SourceKit, fake_server_path());
    lsp.set_extra_env("AFT_FAKE_LSP_PULL", "1");
    lsp.set_extra_env("AFT_FAKE_LSP_SWIFT_INDEX", "1");
}

fn inspect_test(ctx: &AppContext) -> Value {
    inspect_tool_call_outside(
        ctx,
        json!({
            "id": "scope-swift-test-target",
            "command": "inspect",
            "sections": "diagnostics",
            "scope": TEST_SOURCE,
        }),
    )
}

fn open_test_after_startup(ctx: &AppContext, test: &Path) {
    let ready = inspect_test(ctx);
    assert_eq!(ready["inspect_terminal"], "fresh", "{ready:#}");
    let config = ctx.config().clone();
    let opened = ctx.lsp().ensure_file_open(test, &config).unwrap();
    assert_eq!(opened.newly_opened.len(), 1);
}

fn signal_progress(ctx: &AppContext, test: &Path, event: u32, cycle: u32) {
    let config = ctx.config().clone();
    ctx.lsp()
        .client_for_file_mut(test, &config)
        .expect("running Swift checker")
        .send_request::<HoverRequest>(HoverParams {
            text_document_position_params: TextDocumentPositionParams::new(
                TextDocumentIdentifier::new(file_uri(test).parse().unwrap()),
                Position::new(event, cycle),
            ),
            work_done_progress_params: Default::default(),
        })
        .expect("drive fake SourceKit indexing");
}

fn edit_dependency(ctx: &AppContext, root: &Path) {
    change_dependency(ctx, root, "func homeDirectory() -> String { \"/home\" }\n");
}

fn change_dependency(ctx: &AppContext, root: &Path, text: &str) {
    let dependency = write_file(root, "Sources/Library/Library.swift", text);
    let config = ctx.config().clone();
    ctx.lsp()
        .notify_files_watched_changed(&[(dependency, FileChangeType::CHANGED)], &config)
        .expect("notify the Swift checker of a change outside the inspect scope");
}

fn assert_index_pending(reply: &Value) {
    assert_eq!(reply["inspect_terminal"], "partial", "{reply:#}");
    assert_eq!(reply["scope_files"], 1, "{reply:#}");
    assert_eq!(reply["complete"], false, "{reply:#}");
    assert!(reply["gaps"].as_array().unwrap().iter().any(|gap| {
        gap["file"] == TEST_SOURCE
            && gap["cause"]["producer"] == "sourcekit-lsp"
            && gap["cause"]["reason"] == "analysis_progress_pending: the server has not completed analysis of its published reports; retry aft_inspect"
    }), "{reply:#}");
    assert!(
        reply["text"]
            .as_str()
            .unwrap()
            .contains("the checker is still analyzing"),
        "{reply:#}"
    );
    assert!(
        diagnostic_messages_for(reply, TEST_SOURCE).is_empty(),
        "{reply:#}"
    );
}

#[test]
fn scoped_swift_diagnostics_wait_for_dependency_index() {
    let (_temp, root) = fixture_project();
    let test = swift_package(&root);
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    use_fake_sourcekit(&ctx);

    let initial = inspect_test(&ctx);
    assert_eq!(initial["inspect_terminal"], "fresh", "{initial:#}");
    signal_progress(&ctx, &test, 1, 0);
    signal_progress(&ctx, &test, 2, 0);
    let indexed = inspect_test(&ctx);
    assert_eq!(indexed["inspect_terminal"], "fresh", "{indexed:#}");
    assert!(
        diagnostic_messages_for(&indexed, TEST_SOURCE)
            .iter()
            .any(|message| message == PRIVATE_ERROR),
        "{indexed:#}"
    );

    edit_dependency(&ctx, &root);
    assert_index_pending(&inspect_test(&ctx));
    signal_progress(&ctx, &test, 1, 1);
    assert_index_pending(&inspect_test(&ctx));
    signal_progress(&ctx, &test, 2, 1);
    let recovered = inspect_test(&ctx);
    assert_eq!(recovered["inspect_terminal"], "fresh", "{recovered:#}");
    assert_eq!(
        recovered["summary"]["diagnostics"]["errors"], 0,
        "{recovered:#}"
    );

    signal_progress(&ctx, &test, 1, 2);
    assert_index_pending(&inspect_test(&ctx));
}

#[test]
fn scoped_swift_diagnostics_repull_after_index_ends_during_pull() {
    let (_temp, root) = fixture_project();
    let test = swift_package(&root);
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    use_fake_sourcekit(&ctx);

    open_test_after_startup(&ctx, &test);
    edit_dependency(&ctx, &root);
    // Keep the test document open across both inspections so the second one
    // can reuse its cached report unless the late stale reply is withdrawn.
    signal_progress(&ctx, &test, 4, 1);
    assert_index_pending(&inspect_test(&ctx));

    let recovered = inspect_test(&ctx);
    assert_eq!(recovered["inspect_terminal"], "fresh", "{recovered:#}");
    assert_eq!(recovered["complete"], true, "{recovered:#}");
    assert_eq!(
        recovered["summary"]["diagnostics"]["errors"], 0,
        "the second inspect must not reuse the stale pull: {recovered:#}"
    );
}

#[test]
fn swift_index_end_rejects_an_unchanged_document_pull() {
    let (_temp, root) = fixture_project();
    let test = swift_package(&root);
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    use_fake_sourcekit(&ctx);

    open_test_after_startup(&ctx, &test);
    edit_dependency(&ctx, &root);
    let config = ctx.config().clone();
    let pull = || {
        // Hold the manager lock until the request finishes so its own reply
        // handler, not a maintenance drain, must see the queued index end.
        ctx.lsp()
            .pull_file_diagnostics(&test, &config)
            .unwrap()
            .pop()
            .unwrap()
            .outcome
    };
    assert!(matches!(
        pull(),
        PullFileOutcome::Full {
            diagnostic_count: 1
        }
    ));
    signal_progress(&ctx, &test, 5, 1);
    let crossing_reply = pull();
    assert!(
        matches!(&crossing_reply, PullFileOutcome::RequestFailed { reason }
            if reason == "document_changed_while_pulling"),
        "expected to reject the unchanged reply: {crossing_reply:?}"
    );
    assert!(matches!(
        pull(),
        PullFileOutcome::Full {
            diagnostic_count: 0
        }
    ));
}

#[test]
fn scoped_swift_diagnostics_without_index_progress_wait_then_use_legacy_report() {
    let (_temp, root) = fixture_project();
    let test = swift_package(&root);
    let budget_ms = 1_500;
    let ctx = configured_context_with_diagnostics_timeout(&root, budget_ms);
    use_fake_sourcekit(&ctx);
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_SWIFT_SYNCHRONIZE", "unsupported");

    let initial = inspect_test(&ctx);
    assert_eq!(initial["inspect_terminal"], "fresh", "{initial:#}");
    signal_progress(&ctx, &test, 3, 0);
    edit_dependency(&ctx, &root);
    let started = std::time::Instant::now();
    let reply = inspect_test(&ctx);
    assert_eq!(reply["inspect_terminal"], "fresh", "{reply:#}");
    assert_eq!(reply["complete"], true, "{reply:#}");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_millis(budget_ms),
        "legacy diagnostics returned before the index wait expired: {elapsed:?}"
    );
}

fn open_indexed_sourcekit(ctx: &AppContext, test: &Path, mode: &str) {
    {
        let mut lsp = ctx.lsp();
        lsp.override_binary(ServerKind::SourceKit, fake_server_path());
        lsp.set_extra_env("AFT_FAKE_LSP_SWIFT_INDEX", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_SWIFT_SYNCHRONIZE", mode);
        if mode == "unsupported" {
            lsp.set_extra_env("AFT_FAKE_LSP_PULL", "1");
        }
    }

    let initial = inspect_test(ctx);
    assert_eq!(initial["inspect_terminal"], "fresh", "{initial:#}");
    signal_progress(ctx, test, 1, 0);
    signal_progress(ctx, test, 2, 0);
    let indexed = inspect_test(ctx);
    assert_eq!(indexed["inspect_terminal"], "fresh", "{indexed:#}");
    assert!(
        diagnostic_messages_for(&indexed, TEST_SOURCE)
            .iter()
            .any(|message| message == PRIVATE_ERROR),
        "{indexed:#}"
    );

    // An already-open document won't get another push until it is reopened.
    let config = ctx.config().clone();
    assert_eq!(
        ctx.lsp()
            .ensure_file_open(test, &config)
            .unwrap()
            .newly_opened
            .len(),
        1
    );
}

#[test]
fn scoped_swift_diagnostics_reopen_push_document_after_index_completion() {
    let (_temp, root) = fixture_project();
    let test = swift_package(&root);
    let ctx = configured_context_with_diagnostics_timeout(&root, 1_500);
    open_indexed_sourcekit(&ctx, &test, "progress_only");

    edit_dependency(&ctx, &root);
    signal_progress(&ctx, &test, 1, 1);
    signal_progress(&ctx, &test, 2, 1);

    let reply = inspect_test(&ctx);
    assert_eq!(reply["inspect_terminal"], "fresh", "{reply:#}");
    assert_eq!(reply["summary"]["diagnostics"]["errors"], 0, "{reply:#}");

    let config = ctx.config().clone();
    let opened = ctx.lsp().ensure_file_open(&test, &config).unwrap();
    assert!(opened.newly_opened.is_empty());
}

#[test]
fn scoped_swift_diagnostics_synchronize_after_silent_index_update() {
    let (_temp, root) = fixture_project();
    let test = swift_package(&root);
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    open_indexed_sourcekit(&ctx, &test, "ready");
    edit_dependency(&ctx, &root);
    let reply = inspect_test(&ctx);
    assert_eq!(reply["inspect_terminal"], "fresh", "{reply:#}");
    assert_eq!(reply["summary"]["diagnostics"]["errors"], 0, "{reply:#}");
}

#[test]
fn scoped_swift_diagnostics_unsupported_synchronize_falls_back_after_wait() {
    let (_temp, root) = fixture_project();
    let test = swift_package(&root);
    let ctx = configured_context_with_diagnostics_timeout(&root, 1_500);
    open_indexed_sourcekit(&ctx, &test, "unsupported");

    edit_dependency(&ctx, &root);
    let reply = inspect_test(&ctx);
    assert_eq!(reply["inspect_terminal"], "fresh", "{reply:#}");
    assert!(
        diagnostic_messages_for(&reply, TEST_SOURCE)
            .iter()
            .any(|message| message == PRIVATE_ERROR),
        "{reply:#}"
    );

    // A second edit must not probe the unsupported method again.
    change_dependency(
        &ctx,
        &root,
        "func homeDirectory() -> String { \"/other\" }\n",
    );
    let reply = inspect_test(&ctx);
    assert_eq!(reply["inspect_terminal"], "fresh", "{reply:#}");
}

#[test]
fn scoped_swift_diagnostics_synchronize_timeout_does_not_prevent_later_recovery() {
    let (_temp, root) = fixture_project();
    let test = swift_package(&root);
    let ctx = configured_context_with_diagnostics_timeout(&root, 1_500);
    open_indexed_sourcekit(&ctx, &test, "silent_once");
    // Wait for the hover reply so the earlier didOpen diagnostic cannot
    // arrive during the unanswered workspace/synchronize request.
    signal_progress(&ctx, &test, 3, 0);

    edit_dependency(&ctx, &root);
    let started = std::time::Instant::now();
    assert_index_pending(&inspect_test(&ctx));
    assert!(started.elapsed() < std::time::Duration::from_secs(5));

    let recovered = inspect_test(&ctx);
    assert_eq!(recovered["inspect_terminal"], "fresh", "{recovered:#}");
    assert_eq!(
        recovered["summary"]["diagnostics"]["errors"], 0,
        "{recovered:#}"
    );
}
