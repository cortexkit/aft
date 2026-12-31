use super::*;
use aft::commands::{
    apply_patch::handle_apply_patch, batch::handle_batch, edit_match::handle_edit_match,
    edit_symbol::handle_edit_symbol, extract_function::handle_extract_function,
    inline_symbol::handle_inline_symbol,
};
use aft::protocol::Response;
use serde_json::{json, Value};
use std::os::unix::fs::symlink;
use std::path::Path;

const ORIGINAL: &str = "export const value = 1;\n";
const EDITED: &str = "export const value = 2;\n";
const LINK: &str = "src/app.ts";

struct Fixture {
    ctx: AppContext,
    root: PathBuf,
    _temp: tempfile::TempDir,
}

impl Fixture {
    fn new(target: &str, text: &str) -> Self {
        let (_temp, root, _) = typescript_workspace_with_files(&[]);
        let root = crate::helpers::canonicalize_like_product(&root);
        fs::write(root.join(target), text).unwrap();
        symlink(root.join(target), root.join(LINK)).unwrap();
        let ctx = AppContext::new(
            Box::new(TreeSitterProvider::new()),
            crate::context_storage::isolate(Config {
                project_root: Some(root.clone()),
                ..Config::default()
            }),
        )
        .with_test_checkpoint_store();
        {
            let mut lsp = ctx.lsp();
            lsp.override_binary(ServerKind::TypeScript(None), fake_server_path());
            lsp.set_extra_env(
                "AFT_FAKE_LSP_DID_CHANGE_LOG",
                root.join("changes.jsonl").to_str().unwrap(),
            );
        }
        Self { ctx, root, _temp }
    }

    fn edit(&self, handler: Handler, params: Value) -> Response {
        let mut params = params;
        params["wait_ms"] = json!(10_000);
        if params["diagnostics"].is_null() {
            params["diagnostics"] = json!(true);
        }
        let response = handler(
            &RawRequest {
                id: "linked-edit".into(),
                command: "linked-edit".into(),
                params,
                lsp_hints: None,
                session_id: None,
            },
            &self.ctx,
        );
        assert!(response.success, "{:#}", response.data);
        response
    }
}

type Handler = fn(&RawRequest, &AppContext) -> Response;

fn assert_diagnostics(response: &Response, path: &Path) {
    let data = &response.data;
    assert_eq!(data["lsp_complete"], true, "{data:#}");
    let diagnostics = data["lsp_diagnostics"]
        .as_array()
        .expect("diagnostics array");
    assert!(
        diagnostics.iter().any(|d| d["severity"] == "error"),
        "{data:#}"
    );
    for diagnostic in diagnostics {
        assert_eq!(diagnostic["file"], path.to_str().unwrap(), "{data:#}");
    }
}

fn assert_linked_edit(handler: Handler, params: Value, before: &str) {
    let fixture = Fixture::new("src/3f2a", before);
    let response = fixture.edit(handler, params);
    assert_diagnostics(&response, Path::new(LINK));
    assert!(fixture.root.join(LINK).is_symlink());
    assert_ne!(
        fs::read_to_string(fixture.root.join("src/3f2a")).unwrap(),
        before
    );
}

#[test]
fn language_link_reports_diagnostics_for_edit_write_batch_and_symbol_edits() {
    assert_linked_edit(
        handle_edit_match,
        json!({"file": LINK, "match": "= 1", "replacement": "= 2"}),
        ORIGINAL,
    );
    assert_linked_edit(
        handle_write,
        json!({"file": LINK, "content": EDITED, "overwrite": true}),
        ORIGINAL,
    );
    assert_linked_edit(
        handle_batch,
        json!({"file": LINK, "edits": [{"match": "= 1", "replacement": "= 2"}]}),
        ORIGINAL,
    );
    assert_linked_edit(
        handle_edit_symbol,
        json!({"file": LINK, "symbol": "double", "operation": "replace", "content": "export function double(n: number) { return n + n; }"}),
        "export function double(n: number) { return n * 2; }\n",
    );
    assert_linked_edit(
        handle_inline_symbol,
        json!({"file": LINK, "symbol": "double", "call_site_line": 6}),
        "export function double(n: number): number {\n  return n * 2;\n}\n\nexport function useIt(x: number): number {\n  return double(x);\n}\n",
    );
    assert_linked_edit(
        handle_extract_function,
        json!({"file": LINK, "name": "printValue", "start_line": 2, "end_line": 3}),
        "export function printTwice(value: number) {\n  console.log(value);\n  console.log(value);\n}\n",
    );
}

#[test]
fn language_link_reports_diagnostics_for_patch() {
    assert_linked_edit(
        handle_apply_patch,
        json!({"patch_text": format!("*** Begin Patch\n*** Update File: {LINK}\n@@\n-{}\n+{}\n*** End Patch", ORIGINAL.trim_end(), EDITED.trim_end())}),
        ORIGINAL,
    );
}

#[test]
fn language_link_edits_keep_the_open_uri_for_two_links_and_the_target() {
    let target = "src/3f2a";
    let other_link = "src/other.ts";
    let fixture = Fixture::new(target, ORIGINAL);
    symlink(fixture.root.join(target), fixture.root.join(other_link)).unwrap();
    let first = fixture.edit(handle_write, json!({"file": LINK, "content": EDITED}));
    assert_diagnostics(&first, Path::new(LINK));

    let real_text = "export const value = 3;\n";
    let real = fixture.edit(handle_write, json!({"file": target, "content": real_text}));
    assert_diagnostics(&real, &fixture.root.join(target));
    let final_text = "export const value = 4;\n";
    let other = fixture.edit(
        handle_write,
        json!({"file": other_link, "content": final_text}),
    );
    assert_diagnostics(&other, Path::new(other_link));

    let log = fs::read_to_string(fixture.root.join("changes.jsonl")).unwrap();
    for text in [real_text, final_text] {
        assert!(
            log.lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .any(|change| {
                    change["textDocument"]["uri"]
                        .as_str()
                        .is_some_and(|uri| uri.ends_with("/src/app.ts"))
                        && change["contentChanges"][0]["text"] == text
                }),
            "{log}"
        );
    }
    assert_eq!(
        fs::read_to_string(fixture.root.join(target)).unwrap(),
        final_text
    );
}

#[test]
fn language_link_move_by_patch_closes_the_link_or_target_document() {
    let target = "src/3f2a";
    for moved in [LINK, target] {
        let fixture = Fixture::new(target, ORIGINAL);
        let opened = fixture.edit(handle_write, json!({"file": LINK, "content": EDITED}));
        assert_diagnostics(&opened, Path::new(LINK));
        assert!(fixture
            .ctx
            .lsp()
            .document_is_open_for_test(&fixture.root.join(target)));

        let moved_to = "src/moved.ts";
        fixture.edit(handle_apply_patch, json!({
            "diagnostics": false,
            "patch_text": format!("*** Begin Patch\n*** Update File: {moved}\n*** Move to: {moved_to}\n@@\n-{}\n+export const moved = 3;\n*** End Patch", EDITED.trim_end()),
        }));
        assert!(
            collect_event(&mut fixture.ctx.lsp(), |event| matches!(
                event,
                LspEvent::Notification { method, params: Some(params), .. }
                    if method == "custom/documentClosed"
                        && params["uri"].as_str().is_some_and(|uri| uri.ends_with("/src/app.ts"))
            ))
            .is_some(),
            "moving {moved} left the link's URI open"
        );
        assert!(!fixture
            .ctx
            .lsp()
            .document_is_open_for_test(&fixture.root.join(target)));
        if moved == LINK {
            assert_eq!(
                fs::read_to_string(fixture.root.join(target)).unwrap(),
                EDITED
            );
            assert!(!fixture.root.join(LINK).is_symlink());
        } else {
            assert!(fixture.root.join(LINK).is_symlink());
            assert!(!fixture.root.join(target).exists());
        }
        let edited = fixture.edit(handle_write, json!({"file": moved_to, "content": ORIGINAL}));
        assert_diagnostics(&edited, &fixture.root.join(moved_to));
    }
}

#[test]
fn language_link_to_a_typed_target_keeps_the_canonical_diagnostic_path() {
    let target = "src/real.ts";
    let fixture = Fixture::new(target, ORIGINAL);
    let response = fixture.edit(handle_write, json!({"file": LINK, "content": EDITED}));
    assert_diagnostics(&response, &fixture.root.join(target));
    assert_eq!(
        fs::read_to_string(fixture.root.join(target)).unwrap(),
        EDITED
    );
}
