use super::*;

pub(super) fn python_progress_fixture_with_timeout(
    mode: Option<&str>,
    timeout_ms: u64,
) -> (tempfile::TempDir, AppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::write(
        root.join("pyproject.toml"),
        "[project]\nname = 'progress-fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    std::fs::write(root.join("broken.py"), "value: int = 'wrong'\n").unwrap();
    let ctx = configured_context_with_diagnostics_timeout(&root, timeout_ms);
    ctx.lsp()
        .override_binary(ServerKind::Python, fake_server_path());
    if let Some(mode) = mode {
        ctx.lsp()
            .set_extra_env("AFT_FAKE_LSP_ANALYSIS_PROGRESS", mode);
    }
    (dir, ctx)
}

#[test]
fn scoped_pyright_internal_error_is_an_uncovered_file() {
    let (_dir, ctx) = python_progress_fixture(Some("finish"));
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_PYRIGHT_DIAGNOSTIC", "internal-error");
    let response = scoped_diagnostics_inspect(&ctx, "pyright-crash", "broken.py");
    assert_eq!(response["inspect_terminal"], "partial", "{response:#}");
    assert_eq!(
        response["summary"]["diagnostics"]["errors"], 0,
        "{response:#}"
    );
    assert!(
        !response.to_string().contains("An internal error occurred"),
        "{response:#}"
    );
    assert!(
        uncovered_files(&response)
            .iter()
            .any(|(file, _)| file == "broken.py"),
        "{response:#}"
    );
}

#[test]
fn scoped_pyright_type_error_is_a_covered_file() {
    let (_dir, ctx) = python_progress_fixture(Some("finish"));
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_PYRIGHT_DIAGNOSTIC", "type-error");
    let response = scoped_diagnostics_inspect(&ctx, "pyright-type-error", "broken.py");
    assert_eq!(response["inspect_terminal"], "fresh", "{response:#}");
    assert_eq!(
        response["summary"]["diagnostics"]["errors"], 1,
        "{response:#}"
    );
    assert!(uncovered_files(&response).is_empty(), "{response:#}");
}
