use super::*;

pub(super) fn python_progress_fixture(mode: Option<&str>) -> (tempfile::TempDir, AppContext) {
    python_progress_fixture_with_timeout(mode, 3000)
}

const BROKEN: &str = "def render(ready: bool) -> str:\n    if ready:\n        sheet = 'notes'\n    title = sheet.upper()  # BROKEN\n    return title + sheet  # BROKEN\n";
const FIXED: &str = "def render(ready: bool) -> str:\n    sheet = ''\n    if ready:\n        sheet = 'notes'\n    title = sheet.upper()\n    return title\n";

fn patch_python(ctx: &AppContext, patch: String) {
    let response = aft::commands::apply_patch::handle_apply_patch(
        &request(json!({"id":"patch-python", "command":"apply_patch", "patch_text": patch})),
        ctx,
    );
    assert!(
        response.success && response.data["complete"] == true,
        "{response:?}"
    );
}

fn check_python_after_write(binary: &Path, fake: bool, ignored: bool, patch: bool) {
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
        lsp.override_binary(ServerKind::Python, binary.to_path_buf());
        if fake {
            lsp.set_extra_env("AFT_FAKE_LSP_DYNAMIC_PULL", "1");
            lsp.set_extra_env("AFT_FAKE_LSP_DISABLE_PUSH", "1");
            lsp.set_extra_env("AFT_FAKE_LSP_PULL_FROM_CONTENT", "1");
            lsp.set_extra_env("AFT_FAKE_LSP_STALE_RESULT_ON_CHANGE", "1");
        }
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
    let mut before = scoped_diagnostics_inspect(&ctx, "python-before-write", scope);
    if !fake && before["complete"] == false {
        // The real server can replace its diagnostic registration during startup.
        before = scoped_diagnostics_inspect(&ctx, "python-before-write-warm", scope);
    }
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
    if fake || after["complete"] == true {
        assert_eq!(after["complete"], true, "{after:#}");
        assert_eq!(after["summary"]["diagnostics"]["errors"], 0, "{after:#}");
    } else {
        assert!(
            uncovered_files(&after)
                .iter()
                .any(|(file, _)| file == scope),
            "{after:#}"
        );
    }
}

#[test]
fn scoped_python_content_after_apply_patch_to_ignored_file() {
    check_python_after_write(&fake_server_path(), true, true, true);
}

#[test]
fn scoped_python_content_after_outside_write_to_ignored_file() {
    check_python_after_write(&fake_server_path(), true, true, false);
}

#[test]
fn scoped_python_content_after_outside_write_to_project_file() {
    check_python_after_write(&fake_server_path(), true, false, false);
}

#[test]
fn scoped_python_content_after_apply_patch_with_real_pyright() {
    let Some(binary) = std::env::var_os("AFT_TEST_PYRIGHT_LANGSERVER") else {
        eprintln!("skipping real Pyright test: AFT_TEST_PYRIGHT_LANGSERVER not set");
        return;
    };
    let (_temp, root) = fixture_project();
    write_file(&root, "pyproject.toml", "[project]\nname = 'fixture'\n");
    write_file(&root, ".gitignore", "/.cortexkit/\n");
    let scope = ".cortexkit/scripts/checked.py";
    write_file(
        &root,
        scope,
        "first: int = 'wrong'\nsecond: str = 1\nthird: bool = 1\n",
    );
    let ctx = configured_context_with_diagnostics_timeout(&root, 1500);
    ctx.lsp()
        .override_binary(ServerKind::Python, PathBuf::from(binary));

    let mut before = scoped_diagnostics_inspect(&ctx, "python-before-fix", scope);
    for _ in 0..3 {
        if before["complete"] == true {
            break;
        }
        before = scoped_diagnostics_inspect(&ctx, "python-before-fix-warm", scope);
    }
    assert_eq!(before["complete"], true, "{before:#}");
    assert_eq!(before["summary"]["diagnostics"]["errors"], 3, "{before:#}");

    patch_python(
        &ctx,
        format!(
            "*** Begin Patch\n*** Update File: {scope}\n@@\n-first: int = 'wrong'\n-second: str = 1\n-third: bool = 1\n+first: int = 1\n+second: str = 'right'\n+third: bool = True\n*** End Patch"
        ),
    );
    let mut after = scoped_diagnostics_inspect(&ctx, "python-after-fix", scope);
    for _ in 0..3 {
        if after["complete"] == true {
            break;
        }
        after = scoped_diagnostics_inspect(&ctx, "python-after-fix-warm", scope);
    }
    assert_eq!(after["complete"], true, "{after:#}");
    assert_eq!(after["summary"]["diagnostics"]["errors"], 0, "{after:#}");
}
