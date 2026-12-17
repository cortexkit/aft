use std::fs;

use aft::context::AppContext;
use aft::lsp::registry::ServerKind;
use serde_json::Value;

use super::{
    configured_context, diagnostic_messages_for, edit_match_as_opencode, fake_server_path,
    fixture_project, open_with_lsp, scoped_diagnostics_inspect, write_file,
};

fn inspect_kotlin_diagnostics(ctx: &AppContext, id: &str, expected_message: &str) -> Value {
    let (response, _) = crate::helpers::inspect_retrying_once_if(
        || scoped_diagnostics_inspect(ctx, id, "main.kt"),
        |response| {
            // The Kotlin report must already be authoritative and current. Retry
            // only if the independent final filesystem check ran out of time.
            response["complete"] == false
                && response["summary"]["diagnostics"]["coverage"]["authoritative"] == 1
                && diagnostic_messages_for(response, "main.kt")
                    .iter()
                    .any(|message| message == expected_message)
                && response["gaps"].as_array().is_some_and(|gaps| {
                    matches!(gaps.as_slice(), [gap]
                        if gap["kind"] == "stat_verification_incomplete"
                            && gap["reason"] == "file freshness verification exceeded the request budget; retry aft_inspect")
                })
        },
    );
    assert_eq!(response["complete"], true, "{response:#}");
    response
}

#[test]
fn scoped_kotlin_inspect_certifies_unversioned_pushes_after_open_and_edit() {
    let (_temp, root) = fixture_project();
    write_file(
        &root,
        "settings.gradle",
        "rootProject.name = 'diagnostics-fixture'\n",
    );
    let text = "fun main() { val n = 1 }\n";
    let file = crate::helpers::canonicalize_like_product(&write_file(&root, "main.kt", text));
    let ctx = configured_context(&root);
    ctx.lsp()
        .override_binary(ServerKind::KotlinLs, fake_server_path());
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_UNVERSIONED_PUSH", "1");
    // kotlin-language-server constructs PublishDiagnosticsParams(uri,
    // diagnostics) without a version and advertises no diagnostic provider.
    // Keep the document open so this test isolates text sync, not close replies.
    open_with_lsp(&ctx, &file, text);
    inspect_kotlin_diagnostics(&ctx, "kotlin-unversioned-open", "test diagnostic error");
    assert!(ctx.lsp().has_authoritative_report_for_file(&file));

    edit_match_as_opencode(&ctx, "kotlin-unversioned-edit", &file, "n = 1", "n = 2");
    let after = inspect_kotlin_diagnostics(
        &ctx,
        "kotlin-unversioned-after",
        "test diagnostic after change",
    );
    assert!(ctx.lsp().has_authoritative_report_for_file(&file));
    assert!(ctx
        .lsp()
        .diagnostics_store_for_test()
        .entries_for_file(&file)
        .iter()
        .any(|(key, entry)| key.kind == ServerKind::KotlinLs
            && entry.from_receive_order
            && !entry.from_document_pull));
    assert!(
        diagnostic_messages_for(&after, "main.kt")
            .iter()
            .any(|message| message == "test diagnostic after change"),
        "{after:#}"
    );

    fs::write(&file, "fun main() { val n = 3 }\n").unwrap();
    assert!(
        !ctx.lsp().has_authoritative_report_for_file(&file),
        "a later outside write invalidates even a receive-ordered certificate"
    );
}
