#[allow(unused_imports)]
use super::*;

#[test]
fn scoped_typescript_sync_timeout_is_pending_not_clean() {
    let (_temp, root, file) = external_typescript_fixture();
    let ctx = configured_context_with_diagnostics_timeout(&root, 3000);
    configure_fake_rust_and_typescript_lsp(&ctx);
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_TYPESCRIPT_SYNC", "timeout");
    // Let startup finish before measuring the TypeScript diagnostic request's timeout.
    let config = ctx.config();
    let started = crate::test_helpers::settled_lsp(&mut ctx.lsp(), |manager| {
        manager.ensure_server_for_file(&file, &config)
    });
    assert!(!started.is_empty(), "the fake TypeScript server must start");
    let response = scoped_diagnostics_inspect(&ctx, "ts-sync-timeout", "broken.ts");
    assert_eq!(
        response["summary"]["diagnostics"]["coverage"]["authoritative"], 0,
        "{response:#}"
    );
    assert_eq!(uncovered_files(&response).len(), 1, "{response:#}");
    assert!(
        response.to_string().contains("typescript_sync_timeout"),
        "{response:#}"
    );
}
