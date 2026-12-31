use super::*;
use aft::commands::{hashline, read::handle_read};
use aft::hashline::integration::RegistrationRequest;
use aft::protocol::{Response, DEFAULT_SESSION_ID};
use serde_json::{json, Value};

struct Fixture {
    ctx: AppContext,
    root: PathBuf,
    _temp: tempfile::TempDir,
}

impl Fixture {
    fn new(env: &[(&str, &str)]) -> Self {
        let (_temp, root, _) = typescript_workspace_with_files(&["a.ts", "b.ts", "c.ts"]);
        let root = crate::helpers::canonicalize_like_product(&root);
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
                "AFT_FAKE_LSP_WATCHED_GLOBS",
                r#"[{"globPattern":"**/*.ts"}]"#,
            );
            lsp.set_extra_env(
                "AFT_FAKE_LSP_DID_CHANGE_LOG",
                &root.join("documents.jsonl").to_string_lossy(),
            );
            lsp.set_extra_env(
                "AFT_FAKE_LSP_WATCHED_LOG",
                &root.join("watched.jsonl").to_string_lossy(),
            );
            for &(key, value) in env {
                lsp.set_extra_env(key, value);
            }
        }
        assert!(
            ctx.hashline_bindings()
                .register(
                    &root,
                    DEFAULT_SESSION_ID.to_string(),
                    RegistrationRequest {
                        configured_enabled: true,
                        edit_slot_survives: true,
                        read_slot_survives: true,
                    },
                )
                .effective
        );
        Self { ctx, root, _temp }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join("src").join(name)
    }

    fn warm(&self, name: &str) {
        let path = self.path(name);
        let content = fs::read_to_string(&path).unwrap();
        let outcome =
            self.ctx
                .lsp_notify_and_collect_diagnostics(&path, &content, Duration::from_secs(10));
        assert!(
            outcome.complete() && !outcome.diagnostics.is_empty(),
            "{outcome:?}"
        );
    }

    fn tag(&self, name: &str) -> String {
        let response = handle_read(
            &request(
                "read",
                json!({
                    "file": self.path(name), "_hashline_requested_path": format!("src/{name}"),
                }),
            ),
            &self.ctx,
        );
        response.data["hashline_tag"]
            .as_str()
            .expect("tagged read")
            .to_string()
    }

    fn section(&self, name: &str, operation: &str) -> String {
        format!("[src/{name}#{}]\n{operation}", self.tag(name))
    }

    fn edit(&self, patch: &str, diagnostics: bool, wait_ms: u64, preview: bool) -> Response {
        let reply = hashline::handle_edit(
            &request(
                "hashline_edit",
                json!({
                    "patch": patch, "diagnostics": diagnostics, "wait_ms": wait_ms, "preview": preview,
                }),
            ),
            &self.ctx,
        );
        assert!(reply.success, "{:#}", reply.data);
        reply
    }

    fn receipt_fence(&self) {
        // A later document change is acknowledged after the server has logged
        // all earlier document and lifecycle notifications on this connection.
        let path = self.path("c.ts");
        self.ctx
            .lsp()
            .notify_file_changed(
                &path,
                "export const receiptFence = 1;\n",
                &self.ctx.config(),
            )
            .unwrap();
        let log = self.root.join("documents.jsonl");
        wait_until(|| fs::read_to_string(&log).is_ok_and(|text| text.contains("receiptFence")));
    }

    fn document_log(&self) -> String {
        fs::read_to_string(self.root.join("documents.jsonl")).unwrap()
    }

    fn lifecycle(&self) -> Vec<(String, i64)> {
        fs::read_to_string(self.root.join("watched.jsonl"))
            .unwrap_or_default()
            .lines()
            .flat_map(|line| forwarded_changes(&self.root, &serde_json::from_str(line).unwrap()))
            .collect()
    }
}

fn request(command: &str, params: Value) -> RawRequest {
    RawRequest {
        id: command.to_string(),
        command: command.to_string(),
        params,
        lsp_hints: None,
        session_id: None,
    }
}

fn wait_until(ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "fake server did not acknowledge the edit"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn text(reply: &Response) -> String {
    aft::subc_format::format_response("edit", reply, false)
}

#[test]
fn hashline_diagnostics_report_the_error_for_the_written_tag() {
    let fixture = Fixture::new(&[]);
    fixture.warm("a.ts");
    let patch = fixture.section("a.ts", "PUT 1:\n+export const changed = 2;");
    let reply = fixture.edit(&patch, true, 10_000, false);
    assert_eq!(reply.data["lsp_complete"], true);
    assert_eq!(
        reply.data["lsp_diagnostics"][0]["message"],
        "test diagnostic after change"
    );
    assert!(text(&reply)
        .contains("LSP errors detected, please fix:\n  Line 3: test diagnostic after change"));
    let returned_tag = reply.data["final_tags"][0]["tag"].as_str().unwrap();
    assert_eq!(returned_tag, fixture.tag("a.ts"));
    assert!(text(&reply).contains(&format!("[src/a.ts#{returned_tag}]")));
}

#[cfg(unix)]
#[test]
fn hashline_diagnostics_use_the_language_link_and_keep_its_requested_name() {
    let fixture = Fixture::new(&[]);
    let target = fixture.path("3f2a");
    fs::rename(fixture.path("a.ts"), &target).unwrap();
    std::os::unix::fs::symlink(&target, fixture.path("a.ts")).unwrap();

    let patch = fixture.section("a.ts", "PUT 1:\n+export const updated = 2;");
    let reply = fixture.edit(&patch, true, 10_000, false);
    assert_eq!(reply.data["lsp_complete"], true, "{:#}", reply.data);
    assert_eq!(
        reply.data["lsp_diagnostics"][0]["file"], "src/a.ts",
        "{:#}",
        reply.data
    );
    assert!(fixture.path("a.ts").is_symlink());
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "export const updated = 2;\n"
    );
}

#[test]
fn hashline_diagnostics_distinguish_clean_from_uncollected() {
    let fixture = Fixture::new(&[("AFT_FAKE_LSP_CLEAN_AFTER_CHANGE", "1")]);
    fixture.warm("a.ts");
    let patch = fixture.section("a.ts", "PUT 1:\n+export const clean = 2;");
    let reply = fixture.edit(&patch, true, 10_000, false);
    assert_eq!(reply.data["lsp_diagnostics"], json!([]));
    assert_eq!(reply.data["lsp_complete"], true);
    let text = text(&reply);
    assert!(!text.contains("LSP errors detected"), "{text}");
    assert!(!text.contains("diagnostics unknown"), "{text}");
    assert!(!text.contains("LSP server(s)"), "{text}");
}

#[test]
fn hashline_diagnostics_report_when_the_server_is_not_ready() {
    let fixture = Fixture::new(&[]);
    let patch = fixture.section("a.ts", "PUT 1:\n+export const changed = 2;");
    let reply = fixture.edit(&patch, true, 0, false);
    assert_eq!(reply.data["lsp_complete"], false);
    assert_eq!(reply.data["lsp_diagnostics"], json!([]));
    assert!(text(&reply)
        .contains("diagnostics unknown (no authoritative response within the diagnostics budget)"));
}

#[test]
fn hashline_diagnostics_sync_both_files_before_collecting() {
    let fixture = Fixture::new(&[("AFT_FAKE_LSP_PATCH_DEPENDENCY_TEXT", "1")]);
    fs::write(
        fixture.path("a.ts"),
        "import { variant } from './b';\nexport const accepted: 'old' = variant;\n",
    )
    .unwrap();
    fs::write(fixture.path("b.ts"), "export const variant = 'old';\n").unwrap();
    for name in ["b.ts", "a.ts"] {
        let path = fixture.path(name);
        let outcome = fixture.ctx.lsp_notify_and_collect_diagnostics(
            &path,
            &fs::read_to_string(&path).unwrap(),
            Duration::from_secs(10),
        );
        assert!(outcome.complete(), "{outcome:?}");
        if name == "a.ts" {
            assert!(outcome.diagnostics.is_empty(), "{outcome:?}");
        }
    }
    let a = fixture.section("a.ts", "PUT 2:\n+export const changed: 'old' = variant;");
    let b = fixture.section("b.ts", "PUT 1:\n+export const variant = 'new';");
    let reply = fixture.edit(&format!("{a}\n{b}"), true, 10_000, false);
    assert_eq!(reply.data["metadata"]["lsp_file_count"], 2);
    assert_eq!(reply.data["lsp_complete"], true, "{:#}", reply.data);
    let text = text(&reply);
    assert!(text.contains("diagnostics details:"), "{text}");
    assert!(
        text.contains("- src/a.ts:2:")
            && text.contains("Type 'new' is not assignable to type 'old'."),
        "{text}"
    );
}

#[test]
fn hashline_diagnostics_use_the_move_destination_and_publish_lifecycle_events() {
    let fixture = Fixture::new(&[]);
    fixture.warm("a.ts");
    fixture.warm("c.ts");
    let patch = fixture.section("a.ts", "MV src/renamed.ts");
    let reply = fixture.edit(&patch, true, 10_000, false);
    fixture.receipt_fence();
    let changed = fixture.lifecycle();
    assert!(changed.contains(&("src/a.ts".into(), 3)), "{changed:?}");
    assert!(
        changed.contains(&("src/renamed.ts".into(), 1)),
        "{changed:?}"
    );
    assert!(!fixture.path("a.ts").exists());
    assert!(fixture.path("renamed.ts").is_file());
    assert_eq!(reply.data["metadata"]["lsp_file_count"], 1);
    assert_eq!(reply.data["lsp_complete"], true, "{:#}", reply.data);
    let diagnostics = reply.data["lsp_diagnostics"].as_array().unwrap();
    assert!(!diagnostics.is_empty());
    assert!(diagnostics
        .iter()
        .all(|diag| diag["file"].as_str().unwrap().ends_with("renamed.ts")));
}

#[test]
fn hashline_preview_sends_no_document_or_lifecycle_notifications() {
    let fixture = Fixture::new(&[]);
    fixture.warm("a.ts");
    fixture.warm("c.ts");
    let patch = fixture.section(
        "a.ts",
        "PUT 1:\n+export const previewOnly = 2;\nMV src/renamed.ts",
    );
    let reply = fixture.edit(&patch, true, 10_000, true);
    fixture.receipt_fence();
    assert_eq!(reply.data["preview"], true);
    assert!(reply.data.get("lsp_diagnostics").is_none());
    assert!(!fixture.document_log().contains("previewOnly"));
    assert!(fixture.lifecycle().is_empty());
    assert!(fixture.path("a.ts").is_file());
    assert!(!fixture.path("renamed.ts").exists());
}

#[test]
fn hashline_notifies_without_diagnostics_including_file_removals() {
    let fixture = Fixture::new(&[]);
    for name in ["a.ts", "b.ts", "c.ts"] {
        fixture.warm(name);
    }
    let a = fixture.section("a.ts", "PUT 1:\n+export const changedWithoutWait = 2;");
    let b = fixture.section("b.ts", "REM");
    let reply = fixture.edit(&format!("{a}\n{b}"), false, 10_000, false);
    fixture.receipt_fence();
    assert!(reply.data.get("lsp_diagnostics").is_none());
    assert!(reply.data.get("lsp_complete").is_none());
    assert!(fixture.document_log().contains("changedWithoutWait"));
    assert!(fixture.lifecycle().contains(&("src/b.ts".into(), 3)));
    assert!(!fixture.path("b.ts").exists());
}

#[test]
fn hashline_diagnostics_collect_only_written_files_in_a_partial_transaction() {
    let fixture = Fixture::new(&[]);
    for name in ["a.ts", "b.ts", "c.ts"] {
        fixture.warm(name);
    }
    let a = fixture.section("a.ts", "PUT 1:\n+export const applied = 2;");
    let b = fixture.section("b.ts", "PUT 1:\n+export const notApplied = 3;");
    let b_path = fixture.path("b.ts");
    let changed = b_path.clone();
    aft::edit::mutation::set_before_check(
        &b_path,
        Some(Arc::new(move || {
            fs::write(&changed, "export const savedBySomeoneElse = 4;\n").unwrap();
        })),
    );
    let reply = fixture.edit(&format!("{a}\n{b}"), true, 10_000, false);
    aft::edit::mutation::set_before_check(&b_path, None);
    fixture.receipt_fence();
    assert_eq!(reply.data["partial"], true, "{:#}", reply.data);
    assert_eq!(reply.data["metadata"]["lsp_file_count"], 1);
    assert_eq!(reply.data["lsp_complete"], true);
    assert!(reply.data["lsp_diagnostics"][0]["file"]
        .as_str()
        .unwrap()
        .ends_with("a.ts"));
    assert!(!fixture.document_log().contains("notApplied"));
    assert_eq!(
        fs::read_to_string(b_path).unwrap(),
        "export const savedBySomeoneElse = 4;\n"
    );
}

#[test]
fn hashline_diagnostics_wait_does_not_block_another_edit_in_the_same_binding() {
    let signal_dir = tempdir().unwrap();
    let signal = signal_dir.path().join("slow-change");
    let fixture = Fixture::new(&[
        ("AFT_FAKE_LSP_CHANGE_DELAY_MS", "6000"),
        ("AFT_FAKE_LSP_CHANGE_DELAY_SIGNAL", signal.to_str().unwrap()),
    ]);
    fixture.warm("a.ts");
    let a = fixture.section("a.ts", "PUT 1:\n+export const slow = 2;");
    let b = fixture.section("b.ts", "PUT 1:\n+export const fast = 3;");
    thread::scope(|scope| {
        let slow = scope.spawn(|| fixture.edit(&a, true, 10_000, false));
        wait_until(|| signal.is_file());
        let (done, completed) = std::sync::mpsc::channel();
        let fixture = &fixture;
        scope.spawn(move || {
            fixture.edit(&b, false, 0, false);
            done.send(()).unwrap();
        });
        let fast_finished = completed.recv_timeout(Duration::from_secs(3));
        let slow_still_waiting = !slow.is_finished();
        let reply = slow.join().unwrap();
        assert!(
            fast_finished.is_ok() && slow_still_waiting,
            "a second hashline edit waited for the first edit's language server"
        );
        assert_eq!(reply.data["lsp_complete"], true, "{:#}", reply.data);
    });
}
