use super::*;

pub(super) fn python_progress_fixture(mode: Option<&str>) -> (tempfile::TempDir, AppContext) {
    python_progress_fixture_with_timeout(mode, 3000)
}

const BROKEN: &str = "def render(ready: bool) -> str:\n    if ready:\n        sheet = 'notes'\n    title = sheet.upper()  # BROKEN\n    return title + sheet  # BROKEN\n";
const FIXED: &str = "def render(ready: bool) -> str:\n    sheet = ''\n    if ready:\n        sheet = 'notes'\n    title = sheet.upper()\n    return title\n";

pub(super) fn patch_python(ctx: &AppContext, patch: String) {
    let response = aft::commands::apply_patch::handle_apply_patch(
        &request(json!({"id":"patch-python", "command":"apply_patch", "patch_text": patch})),
        ctx,
    );
    assert!(
        response.success && response.data["complete"] == true,
        "{response:?}"
    );
}

fn check_fake_python_after_write(ignored: bool, patch: bool) {
    let (_temp, root) = fixture_project();
    write_file(&root, "pyproject.toml", "[project]\nname = 'fixture'\n");
    write_file(&root, ".gitignore", "/notes/\n");
    let scope = if ignored {
        "notes/proof.py"
    } else {
        "proof.py"
    };
    let file = root.join(scope);
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    {
        let mut lsp = ctx.lsp();
        lsp.override_binary(ServerKind::Python, fake_server_path());
        lsp.set_extra_env("AFT_FAKE_LSP_DYNAMIC_PULL", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_DISABLE_PUSH", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_PULL_FROM_CONTENT", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_STALE_RESULT_ON_CHANGE", "1");
    }
    patch_python(
        &ctx,
        format!(
            "*** Begin Patch\n*** Add File: {scope}\n{}*** End Patch",
            BROKEN
                .lines()
                .map(|line| format!("+{line}\n"))
                .collect::<String>()
        ),
    );
    let before = scoped_diagnostics_inspect(&ctx, "python-before-write", scope);
    assert_eq!(before["complete"], true, "{before:#}");
    assert_eq!(before["summary"]["diagnostics"]["errors"], 2, "{before:#}");

    if patch {
        patch_python(
            &ctx,
            format!(
                "*** Begin Patch\n*** Update File: {scope}\n@@\n{}{}*** End Patch",
                BROKEN
                    .lines()
                    .map(|line| format!("-{line}\n"))
                    .collect::<String>(),
                FIXED
                    .lines()
                    .map(|line| format!("+{line}\n"))
                    .collect::<String>(),
            ),
        );
    } else {
        fs::write(&file, FIXED).unwrap();
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), FIXED);
    let after = scoped_diagnostics_inspect(&ctx, "python-after-write", scope);
    assert_eq!(after["complete"], true, "{after:#}");
    assert_eq!(after["summary"]["diagnostics"]["errors"], 0, "{after:#}");
}

#[test]
fn scoped_python_content_after_apply_patch_to_ignored_file() {
    check_fake_python_after_write(true, true);
}

#[test]
fn scoped_python_content_after_outside_write_to_ignored_file() {
    check_fake_python_after_write(true, false);
}

#[test]
fn scoped_python_content_after_outside_write_to_project_file() {
    check_fake_python_after_write(false, false);
}

#[test]
fn scoped_python_content_after_apply_patch_with_real_pyright() {
    let Some(binary) = real_pyright() else {
        return;
    };
    check_python_clean_after_apply_patch(&binary, false, false);
}

#[test]
fn scoped_python_push_after_apply_patch_with_real_pyright() {
    let Some(binary) = real_pyright() else {
        return;
    };
    check_python_clean_after_apply_patch(&binary, true, false);
}

#[test]
fn scoped_python_push_after_apply_patch_with_fake_server() {
    check_python_clean_after_apply_patch(&fake_server_path(), true, true);
}

fn real_pyright() -> Option<PathBuf> {
    let Some(binary) = std::env::var_os("AFT_TEST_PYRIGHT_LANGSERVER") else {
        eprintln!("skipping real Pyright test: AFT_TEST_PYRIGHT_LANGSERVER not set");
        return None;
    };
    Some(PathBuf::from(binary))
}

fn check_python_clean_after_apply_patch(binary: &Path, push_only: bool, fake: bool) {
    let (_temp, root) = fixture_project();
    write_file(&root, "pyproject.toml", "[project]\nname = 'fixture'\n");
    write_file(&root, ".gitignore", "/.cortexkit/\n");
    let scope = ".cortexkit/scripts/checked.py";
    write_file(
        &root,
        scope,
        "first: int = 'wrong'\nsecond: str = 1\nthird: bool = 1\n",
    );
    let ctx = configured_context_with_diagnostics_timeout(&root, 30_000);
    {
        let mut lsp = ctx.lsp();
        lsp.override_binary(ServerKind::Python, binary.to_path_buf());
        if fake {
            lsp.set_extra_env("AFT_FAKE_LSP_CLEAN_AFTER_CHANGE", "1");
        }
    }
    if push_only {
        ctx.update_config(|config| {
            config.lsp_servers.push(aft::config::UserServerDef {
                id: "python".into(),
                extensions: vec!["py".into()],
                binary: String::new(),
                args: Vec::new(),
                root_markers: vec!["pyproject.toml".into()],
                env: Default::default(),
                initialization_options: Some(json!({"disablePullDiagnostics":true})),
                disabled: false,
            });
        });
    }

    let mut before = scoped_diagnostics_inspect(&ctx, "python-before-fix", scope);
    for _ in 0..3 {
        if before["complete"] == true {
            break;
        }
        before = scoped_diagnostics_inspect(&ctx, "python-before-fix-warm", scope);
    }
    assert_eq!(before["complete"], true, "{before:#}");
    let initial_errors = if fake { 1 } else { 3 };
    assert_eq!(
        before["summary"]["diagnostics"]["errors"], initial_errors,
        "{before:#}"
    );

    if push_only {
        let file = root.join(scope);
        let config = ctx.config();
        crate::test_helpers::settled_lsp(&mut ctx.lsp(), |lsp| {
            lsp.ensure_file_open(&file, &config)
        })
        .unwrap();
    }
    patch_python(
        &ctx,
        format!(
            "*** Begin Patch\n*** Update File: {scope}\n@@\n-first: int = 'wrong'\n-second: str = 1\n-third: bool = 1\n+first: int = 1\n+second: str = 'right'\n+third: bool = True\n*** End Patch"
        ),
    );
    if push_only {
        // Record the clean push late enough that it is still provisional
        // two seconds after didChange. Inspect in that interval.
        let edited_at = Instant::now();
        let file = root.join(scope);
        thread::sleep(Duration::from_secs(1));
        loop {
            let mut lsp = ctx.lsp();
            lsp.drain_events();
            if lsp.has_diagnostic_report_for_file(&file) {
                assert!(
                    !lsp.has_authoritative_report_for_file(&file),
                    "the current push must still be provisional"
                );
                break;
            }
            assert!(
                edited_at.elapsed() < Duration::from_millis(1800),
                "the server did not publish the current report before the input grace expired"
            );
            drop(lsp);
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(
            (edited_at + Duration::from_millis(2200)).saturating_duration_since(Instant::now()),
        );
    }
    for id in ["python-after-fix", "python-after-fix-warm"] {
        let after = scoped_diagnostics_inspect(&ctx, id, scope);
        assert_eq!(after["complete"], true, "{after:#}");
        assert_eq!(after["summary"]["diagnostics"]["errors"], 0, "{after:#}");
    }
}
