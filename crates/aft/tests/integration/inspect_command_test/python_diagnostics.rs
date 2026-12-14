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

/// Lines of `log` (one per fake server process when it is the start log).
fn log_lines(log: &Path) -> usize {
    std::fs::read_to_string(log).map_or(0, |text| text.lines().count())
}

fn whole_file_patch(scope: &str, before: &str, after: &str) -> String {
    let lines = |text: &str, sign: char| {
        text.lines()
            .map(|line| format!("{sign}{line}\n"))
            .collect::<String>()
    };
    format!(
        "*** Begin Patch\n*** Update File: {scope}\n@@\n{}{}*** End Patch",
        lines(before, '-'),
        lines(after, '+')
    )
}

/// Pyright 1.1.414 can crash on a file outside its program once AFT has
/// closed it and opened it again: a scoped inspect opens and closes the file,
/// an edit opens it again, and from then on that server answers every pull
/// with its stored internal-error record. One restart of the server clears it.
#[test]
fn scoped_pyright_crash_after_reopen_is_cleared_by_one_restart() {
    check_reopen_crash_restart(None, false, false);
}

/// With every language-server slot taken, the replaced process holds its slot
/// until it has shut down; the replacement still starts once it is released.
#[test]
fn pyright_crash_restart_waits_for_the_replaced_servers_slot() {
    check_reopen_crash_restart(Some(1), false, false);
}

/// Restarting the server for one file clears every report that server
/// stored. Another file of the same request, answered before the restart,
/// keeps its answer.
#[test]
fn pyright_crash_restart_keeps_other_files_answers_in_the_same_request() {
    check_reopen_crash_restart(None, true, false);
}

/// Pyright registers its document-diagnostics provider after its startup
/// finishes, so the replacement may not accept a pull at first. The repull
/// waits for the registration instead of giving up.
#[test]
fn pyright_crash_restart_waits_for_the_replacements_late_pull_registration() {
    check_reopen_crash_restart(None, false, true);
}

fn check_reopen_crash_restart(
    max_servers: Option<usize>,
    with_other_file: bool,
    late_registration: bool,
) {
    let (_temp, root) = fixture_project();
    let logs = tempfile::tempdir().unwrap();
    let starts = logs.path().join("python-starts.log");
    write_file(&root, "pyproject.toml", "[project]\nname = 'fixture'\n");
    write_file(&root, ".gitignore", "/.cortexkit/\n");
    let scope = ".cortexkit/designs/before_sessions.py";
    let other = ".cortexkit/designs/after_sessions.py";
    let broken = "match = None\nvalue = match.group(1)  # BROKEN\n";
    let fixed = "match = None\nvalue = match and match.group(1)\n";
    write_file(&root, scope, broken);
    write_file(&root, other, "other = 1  # BROKEN\n");
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    if let Some(max_servers) = max_servers {
        ctx.update_config(|config| {
            config.lsp_max_servers = max_servers;
            config.lsp_user_max_servers = Some(max_servers);
        });
    }
    {
        let mut lsp = ctx.lsp();
        lsp.override_binary(ServerKind::Python, fake_server_path());
        lsp.set_extra_env("AFT_FAKE_LSP_DYNAMIC_PULL", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_DISABLE_PUSH", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_PULL_FROM_CONTENT", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_PYRIGHT_REOPEN_CRASH", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_START_LOG", starts.to_str().unwrap());
        if late_registration {
            lsp.set_extra_env("AFT_FAKE_LSP_REGISTER_DIAGNOSTICS_DELAY_MS", "1500");
        }
    }

    let before = scoped_diagnostics_inspect(&ctx, "pyright-reopen-before", scope);
    assert_eq!(before["complete"], true, "{before:#}");
    assert_eq!(before["summary"]["diagnostics"]["errors"], 1, "{before:#}");
    assert_eq!(log_lines(&starts), 1);
    // The ignored file is outside the project walk, but diagnostics check it,
    // so the scope line counts it too.
    let text = before["text"].as_str().expect("rendered text");
    assert!(
        text.lines().any(|line| line == "scope: 1 root, 1 file"),
        "{text}"
    );

    super::python_content::patch_python(&ctx, whole_file_patch(scope, broken, fixed));
    // The other file was never opened in the old server, so that server
    // answers it normally before the crashed file restarts it.
    let after = if with_other_file {
        inspect_tool_call(
            &ctx,
            json!({
                "id": "pyright-reopen-after-two-files", "command": "inspect",
                "scope": [scope, other], "sections": "diagnostics", "topK": 20,
            }),
        )
    } else {
        scoped_diagnostics_inspect(&ctx, "pyright-reopen-after", scope)
    };
    let errors = u64::from(with_other_file);
    assert_eq!(after["inspect_terminal"], "fresh", "{after:#}");
    assert_eq!(after["complete"], true, "{after:#}");
    assert_eq!(
        after["summary"]["diagnostics"]["errors"], errors,
        "{after:#}"
    );
    assert!(uncovered_files(&after).is_empty(), "{after:#}");
    assert!(
        diagnostic_messages_for(&after, scope).is_empty(),
        "{after:#}"
    );
    if with_other_file {
        assert!(
            !diagnostic_messages_for(&after, other).is_empty(),
            "{after:#}"
        );
    }
    assert_eq!(log_lines(&starts), 2, "exactly one restart");
}

/// A file whose checker crashes on every server gets one restart, then is
/// reported as not checked without advice to retry, and a later inspect of
/// the same text does not restart the server again.
#[test]
fn scoped_pyright_crash_surviving_a_restart_is_reported_without_a_second_restart() {
    let (_dir, ctx, log) = dynamic_python_pull_fixture();
    let starts = log.with_file_name("python-starts.log");
    {
        let mut lsp = ctx.lsp();
        lsp.set_extra_env("AFT_FAKE_LSP_PYRIGHT_DIAGNOSTIC", "internal-error");
        lsp.set_extra_env("AFT_FAKE_LSP_START_LOG", starts.to_str().unwrap());
    }
    for (id, expected_starts) in [("pyright-crash-first", 2), ("pyright-crash-again", 2)] {
        let response = scoped_diagnostics_inspect(&ctx, id, "broken.py");
        assert_pyright_file_unchecked(&response);
        assert!(
            response["gaps"]
                .as_array()
                .is_some_and(|gaps| gaps.iter().any(|gap| {
                    gap["file"] == "broken.py"
                        && gap["cause"]["reason"].as_str().is_some_and(|reason| {
                            reason.starts_with("checker_crashed_after_restart:")
                        })
                })),
            "{response:#}"
        );
        let text = response["text"].as_str().expect("rendered text");
        assert!(
            text.contains(
                "the checker crashed, even after a restart. Run pyright on the file directly to check it."
            ),
            "{text}"
        );
        assert!(!text.contains("Retry in about a minute"), "{text}");
        assert_eq!(log_lines(&starts), expected_starts, "{id}");
    }
}
