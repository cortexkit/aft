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
    assert_pyright_file_unchecked(&response);
}

#[test]
fn scoped_pyright_pulled_internal_error_is_an_uncovered_file() {
    let (_dir, ctx, log) = dynamic_python_pull_fixture();
    {
        let mut lsp = ctx.lsp();
        lsp.set_extra_env("AFT_FAKE_LSP_PYRIGHT_DIAGNOSTIC", "internal-error");
        lsp.set_extra_env("VSCODE_NLS_CONFIG", r#"{"locale":"de"}"#);
    }
    let response = scoped_diagnostics_inspect(&ctx, "pyright-pulled-crash", "broken.py");
    assert_pyright_file_unchecked(&response);
    let log = std::fs::read_to_string(log).unwrap();
    assert!(log.contains("pull registered=true"), "{log}");
    assert!(log.contains(r#"locale={"locale":"en"}"#), "{log}");
}

#[test]
fn unscoped_inspect_names_the_file_after_a_pyright_crash() {
    let (_dir, ctx) = python_progress_fixture(Some("finish"));
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_PYRIGHT_DIAGNOSTIC", "internal-error");
    let scoped = scoped_diagnostics_inspect(&ctx, "warm-pyright-crash", "broken.py");
    assert_pyright_file_unchecked(&scoped);

    let project = inspect_tool_call(
        &ctx,
        json!({"id":"project-pyright-crash", "command":"inspect", "sections":["diagnostics"]}),
    );
    assert_pyright_file_unchecked(&project);
    assert!(
        project["summary"]["diagnostics"]["by_producer"]["python"]["errors"].is_null(),
        "{project:#}"
    );
}

fn assert_pyright_file_unchecked(response: &Value) {
    assert_eq!(response["inspect_terminal"], "partial", "{response:#}");
    assert!(
        response["summary"]["diagnostics"]["errors"].is_null(),
        "{response:#}"
    );
    assert!(
        diagnostic_messages_for(response, "broken.py").is_empty(),
        "{response:#}"
    );
    assert!(
        response["gaps"]
            .as_array()
            .is_some_and(|gaps| gaps.iter().any(|gap| {
                gap["kind"] == "uncovered_file"
                    && gap["file"] == "broken.py"
                    && gap["reason"]
                        == "no LSP producer has a current diagnostic report for this file"
                    && gap["cause"]["producer"] == "python"
            })),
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
