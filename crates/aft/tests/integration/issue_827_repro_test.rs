//! Regression tests for AST search and replace, driven through the agent
//! tool path (`tool_call`), which is what the OpenCode plugin sends.
//!
//! Issue #827 (`ast_grep_replace` / `ast_grep_search`): a dry run refuses a
//! rewrite that apply would refuse for invalid syntax, and a variadic capture
//! is displayed as its source text instead of its node texts joined by commas.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::helpers::AftProcess;

fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("create temp project");
    // Canonical root so fixture paths agree with the paths the tool reports.
    let root = fs::canonicalize(dir.path()).expect("canonical project root");
    for (name, body) in files {
        fs::write(root.join(name), body).expect("write fixture");
    }
    (dir, root)
}

fn configured(root: &Path) -> AftProcess {
    let mut aft = AftProcess::spawn();
    let resp = aft.configure(root);
    assert_eq!(resp["success"], true, "configure should succeed: {resp:?}");
    aft
}

fn tool_call(aft: &mut AftProcess, id: &str, name: &str, arguments: Value) -> Value {
    aft.send(
        &json!({ "id": id, "command": "tool_call", "name": name, "arguments": arguments })
            .to_string(),
    )
}

/// The agent-visible reply: rendered text on success, the message on failure.
fn reply_text(resp: &Value) -> String {
    resp["text"]
        .as_str()
        .or_else(|| resp["message"].as_str())
        .unwrap_or_default()
        .to_string()
}

// AST search and replace regression cases
// ---------------------------------------------------------------------------

#[test]
fn ast_replace_dry_run_refuses_rewrite_that_apply_would_refuse() {
    let original = "foo(1, 2);\nfoo(3, 4);\n";
    let (_dir, root) = project(&[("dry.ts", original)]);
    let mut aft = configured(&root);
    let args = |dry_run: bool| {
        json!({
            "pattern": "foo($A, $B)",
            "rewrite": "bar($B, $A",
            "lang": "typescript",
            "paths": ["dry.ts"],
            "dryRun": dry_run,
        })
    };

    // Control: apply refuses this rewrite today.
    let applied = tool_call(&mut aft, "apply", "ast_replace", args(false));
    assert_eq!(applied["success"], false, "apply must refuse: {applied:?}");
    assert!(
        reply_text(&applied).contains("syntax validation"),
        "{applied:?}"
    );

    let preview = tool_call(&mut aft, "preview", "ast_replace", args(true));
    let text = reply_text(&preview);
    assert!(
        text.contains("syntax validation"),
        "the preview must report the same syntax refusal as apply, got success={} text:\n{text}",
        preview["success"]
    );
    assert!(
        !text.contains("Would replace"),
        "the preview must not promise a replacement apply refuses:\n{text}"
    );
    assert_eq!(preview["success"], false, "{preview:?}");
    assert_eq!(preview["code"], "invalid_rewrite", "{preview:?}");
    let file = fs::canonicalize(root.join("dry.ts")).unwrap();
    assert_eq!(
        text,
        format!(
            "ast_replace: dry run: rewritten code failed syntax validation in {}; apply would refuse this rewrite (no files were written)",
            file.display()
        ),
        "the preview must name the refused file"
    );
    assert_eq!(fs::read_to_string(root.join("dry.ts")).unwrap(), original);

    aft.shutdown();
}

#[test]
fn ast_search_renders_variadic_capture_as_source_text() {
    let (_dir, root) = project(&[("search.ts", "foo(1, 2);\n")]);
    let mut aft = configured(&root);

    let resp = tool_call(
        &mut aft,
        "search",
        "ast_search",
        json!({ "pattern": "foo($$$A)", "lang": "typescript", "paths": ["search.ts"] }),
    );
    assert_eq!(resp["success"], true, "search should succeed: {resp:?}");
    let text = reply_text(&resp);
    assert!(
        text.lines().any(|line| line.trim() == "$A: 1, 2"),
        "variadic capture should show its source text:\n{text}"
    );

    aft.shutdown();
}

// ---------------------------------------------------------------------------
// Line endings: a line comment ends at `\r` as well as `\n`
// ---------------------------------------------------------------------------
