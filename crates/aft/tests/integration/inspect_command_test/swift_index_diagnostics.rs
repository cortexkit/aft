use super::*;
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
    let dependency = write_file(
        root,
        "Sources/Library/Library.swift",
        "func homeDirectory() -> String { \"/home\" }\n",
    );
    let config = ctx.config().clone();
    ctx.lsp()
        .notify_files_watched_changed(&[(dependency, FileChangeType::CHANGED)], &config)
        .expect("notify the Swift checker of a change outside the inspect scope");
}

fn assert_index_pending(reply: &Value, test: &Path) {
    assert_eq!(reply["inspect_terminal"], "partial", "{reply:#}");
    assert_eq!(reply["scope_files"], 1, "{reply:#}");
    assert_eq!(reply["complete"], false, "{reply:#}");
    assert!(reply["gaps"].as_array().unwrap().iter().any(|gap| {
        gap["file"] == diagnostic_path(test)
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
        diagnostic_messages_for(reply, &diagnostic_path(test)).is_empty(),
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
    assert_index_pending(&inspect_test(&ctx), &test);
    signal_progress(&ctx, &test, 2, 0);
    let indexed = inspect_test(&ctx);
    assert_eq!(indexed["inspect_terminal"], "fresh", "{indexed:#}");
    assert!(
        diagnostic_messages_for(&indexed, &diagnostic_path(&test))
            .iter()
            .any(|message| message == PRIVATE_ERROR),
        "{indexed:#}"
    );

    edit_dependency(&ctx, &root);
    assert_index_pending(&inspect_test(&ctx), &test);
    signal_progress(&ctx, &test, 1, 1);
    assert_index_pending(&inspect_test(&ctx), &test);
    signal_progress(&ctx, &test, 2, 1);
    let recovered = inspect_test(&ctx);
    assert_eq!(recovered["inspect_terminal"], "fresh", "{recovered:#}");
    assert_eq!(
        recovered["summary"]["diagnostics"]["errors"], 0,
        "{recovered:#}"
    );
}

#[test]
fn scoped_swift_diagnostics_without_index_progress_keep_file_freshness() {
    let (_temp, root) = fixture_project();
    let test = swift_package(&root);
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    use_fake_sourcekit(&ctx);

    let initial = inspect_test(&ctx);
    assert_eq!(initial["inspect_terminal"], "fresh", "{initial:#}");
    signal_progress(&ctx, &test, 3, 0);
    edit_dependency(&ctx, &root);
    let reply = inspect_test(&ctx);
    assert_eq!(reply["inspect_terminal"], "fresh", "{reply:#}");
    assert_eq!(reply["complete"], true, "{reply:#}");
}
