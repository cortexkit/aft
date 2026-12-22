use super::*;
use crate::helpers::inspect_retrying_once_if;
use aft_base::dir_identity::dir_identity;

#[path = "swift_index_diagnostics.rs"]
mod swift_index_diagnostics;

fn write_rust_workspace(outside: &Path) -> PathBuf {
    write_file(
        outside,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/side\"]\nresolver = \"2\"\n",
    );
    write_file(
        outside,
        "crates/side/Cargo.toml",
        "[package]\nname = \"side\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(outside, "crates/side/src/lib.rs", "pub fn side() {}\n")
}

#[test]
fn scoped_rust_diagnostics_follow_live_session_approved_folders() {
    use aft_engine::context::external_checkouts::ProjectFolderReaders;

    let (_temp, root) = fixture_project();
    let enclosing = root.with_file_name("enclosing-workspace");
    let approved = enclosing.join("approved-folder");
    write_file(
        &enclosing,
        "Cargo.toml",
        "[workspace]\nmembers = [\"approved-folder\"]\nresolver = \"2\"\n",
    );
    write_file(
        &approved,
        "Cargo.toml",
        "[package]\nname = \"side\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let file = write_file(&approved, "src/lib.rs", "pub fn side() {}\n");
    let approved = crate::helpers::canonicalize_like_product(&approved);
    let ctx = configured_context(&root);
    configure_fake_rust_lsp(&ctx);
    ctx.lsp().set_extra_env("AFT_FAKE_LSP_PULL", "1");
    ctx.lsp().set_extra_env("AFT_FAKE_LSP_DISABLE_PUSH", "1");

    let request = |id, session| {
        inspect_tool_call_outside(
            &ctx,
            json!({
                "id": id, "session_id": session, "command": "inspect",
                "sections": "diagnostics", "scope": file,
            }),
        )
    };
    let refused = |response: Value| {
        assert_eq!(response["inspect_terminal"], "partial", "{response:#}");
        assert_eq!(
            response["text"].as_str().and_then(|text| text.lines().next()),
            Some("PARTIAL: Rust wasn't checked for errors (outside this session's project folder; AFT runs the Rust checker only inside it)."),
            "{response:#}"
        );
    };
    let session = "chat-with-approved-folder";
    refused(request("before-approval", session));

    let mut folders = ProjectFolderReaders::default();
    let origin = ctx.canonical_cache_root_opt().expect("configured root");
    let enclosing = crate::helpers::canonicalize_like_product(&enclosing);
    for folder in [&enclosing, &approved] {
        folders.record_approved(&origin, session, folder, dir_identity(folder).unwrap());
    }
    ctx.app().publish_project_folder_readers(folders);
    assert!(
        ctx.approved_project_folders(session).contains(&approved),
        "the configured cache root must address the same folder publication"
    );
    let diagnostics =
        crate::helpers::inspect_retrying_cold_deadline(|| request("after-approval", session));
    let file = diagnostic_path(&crate::helpers::canonicalize_like_product(&file));
    assert_eq!(
        diagnostic_messages_for(&diagnostics, &file),
        vec!["test pull diagnostic".to_string()],
        "{diagnostics:#}"
    );
    assert_eq!(
        ctx.lsp().active_server_keys(),
        vec![ServerKey {
            kind: ServerKind::Rust,
            root: approved
        }],
        "the enclosing Cargo workspace must not own the approved folder's analyzer"
    );
    refused(request(
        "same-file-different-chat",
        "chat-without-approved-folder",
    ));

    ctx.app().publish_project_folder_readers(Default::default());
    refused(request("after-removal", session));
}

#[test]
fn saved_external_rust_errors_stay_in_the_approved_scope() {
    use aft_engine::context::external_checkouts::ProjectFolderReaders;

    let (_temp, root) = fixture_project();
    let approved = root.with_file_name("external-rust-workspace");
    let file = write_rust_workspace(&approved);
    write_file(
        &approved,
        "Cargo.lock",
        "version = 4\n[[package]]\nname = \"side\"\nversion = \"0.1.0\"\n",
    );

    let ctx = configured_context(&root);
    {
        let fake = fake_server_path();
        let mut lsp = ctx.lsp();
        lsp.override_binary(ServerKind::Rust, fake.clone());
        lsp.set_extra_env("AFT_FAKE_LSP_PULL", "1");
        lsp.set_extra_env("AFT_FAKE_LSP_DISABLE_PUSH", "1");
        // Inspect runs Cargo itself. Script that report and the version probe so
        // the saved-check assertion does not depend on toolchain startup time.
        lsp.set_extra_env("CARGO", fake.to_str().unwrap());
        lsp.set_extra_env("RUSTC", fake.to_str().unwrap());
        lsp.set_extra_env("AFT_FAKE_CARGO_CHECK", "1");
        lsp.set_extra_env("AFT_FAKE_CARGO_CHECK_ERROR_FILE", "crates/side/src/lib.rs");
    }

    let session = "chat-with-saved-external-rust-check";
    let request = |id, scoped| {
        crate::helpers::inspect_retrying_cold_deadline(|| {
            let mut payload = json!({
                "id": id, "session_id": session, "command": "inspect", "sections": "diagnostics",
            });
            if scoped {
                payload["scope"] = json!(file);
            }
            inspect_tool_call_outside(&ctx, payload)
        })
    };
    let baseline = request("before-scoped-check", false);

    let mut folders = ProjectFolderReaders::default();
    let origin = ctx.canonical_cache_root_opt().expect("configured root");
    let approved = crate::helpers::canonicalize_like_product(&approved);
    folders.record_approved(
        &origin,
        session,
        &approved,
        dir_identity(&approved).unwrap(),
    );
    ctx.app().publish_project_folder_readers(folders);

    let scoped = request("scoped-saved-error", true);
    let file_display = diagnostic_path(&crate::helpers::canonicalize_like_product(&file));
    assert_eq!(scoped["inspect_terminal"], "fresh", "{scoped:#}");
    assert!(
        scoped["details"]["diagnostics"]
            .as_array()
            .is_some_and(|diagnostics| diagnostics.iter().any(|row| {
                row["file"] == file_display
                    && row["message"] == "mismatched types"
                    && row["source"] == "cargo check (aft_inspect)"
            })),
        "approved scoped inspect must see the explicit Cargo diagnostic: {scoped:#}"
    );
    assert!(
        rust_readiness::has_saved_compiler_check(&scoped["summary"]["diagnostics"]),
        "{scoped:#}"
    );

    let unscoped_approved = request("unscoped-while-approved", false);
    ctx.app().publish_project_folder_readers(Default::default());
    let unscoped_revoked = request("unscoped-after-revocation", false);
    let scoped_revoked = request("scoped-after-revocation", true);
    let before = diagnostic_messages_for(&unscoped_approved, &file_display);
    let after = diagnostic_messages_for(&unscoped_revoked, &file_display);
    assert_eq!(
        (before, after),
        (Vec::<String>::new(), Vec::<String>::new()),
        "unscoped inspect must never display external compiler errors"
    );
    for unscoped in [&unscoped_approved, &unscoped_revoked] {
        assert_eq!(
            unscoped["summary"]["diagnostics"]["errors"],
            baseline["summary"]["diagnostics"]["errors"],
            "unscoped inspect must not count external compiler errors: {unscoped:#}"
        );
        assert!(
            !rust_readiness::has_saved_compiler_check(&unscoped["summary"]["diagnostics"]),
            "the external saved check must not certify the local workspace: {unscoped:#}"
        );
    }
    assert_eq!(
        scoped_revoked["inspect_terminal"], "partial",
        "{scoped_revoked:#}"
    );
    assert!(
        diagnostic_messages_for(&scoped_revoked, &file_display).is_empty(),
        "{scoped_revoked:#}"
    );
}

#[test]
fn scoped_diagnostics_distinguishes_external_rust_workspace_from_missing_manifest() {
    let (_temp, root) = fixture_project();
    let outside = root.with_file_name("sibling-checkout");
    let file = write_rust_workspace(&outside);
    write_file(&root, "src/lib.rs", "pub fn local() {}\n");
    let ctx = configured_context(&root);

    let outside = inspect_tool_call_outside(
        &ctx,
        json!({
            "id": "inspect-outside-rust-workspace",
            "command": "inspect",
            "sections": "diagnostics",
            "scope": file,
        }),
    );
    assert_eq!(outside["inspect_terminal"], "partial", "{outside:#}");
    assert_eq!(outside["complete"], false, "{outside:#}");
    let text = outside["text"].as_str().expect("rendered diagnostics");
    assert_eq!(
        text.lines().next(),
        Some("PARTIAL: Rust wasn't checked for errors (outside this session's project folder; AFT runs the Rust checker only inside it)."),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line == "- Rust errors: 1 file; outside this session's project folder."),
        "{text}"
    );
    assert!(!text.contains("no project file"), "{text}");

    let inside =
        scoped_diagnostics_inspect(&ctx, "inspect-inside-rust-missing-manifest", "src/lib.rs");
    assert_eq!(inside["inspect_terminal"], "partial", "{inside:#}");
    assert_eq!(inside["complete"], false, "{inside:#}");
    let text = inside["text"].as_str().expect("rendered diagnostics");
    assert_eq!(
        text.lines().next(),
        Some("PARTIAL: Rust wasn't checked for errors (no project file (such as Cargo.toml) was found for them)."),
        "{text}"
    );
    assert!(
        text.lines().any(|line| line
            == "- Rust errors: 1 file; no project file (such as Cargo.toml) was found for them."),
        "{text}"
    );
}

#[test]
fn scoped_diagnostics_starts_external_typescript_but_not_rust() {
    let (_temp, root) = fixture_project();
    let outside = root.with_file_name("sibling-checkout");
    let rust = write_rust_workspace(&outside);
    write_file(&outside, "tsconfig.json", "{\"include\":[\"*.ts\"]}\n");
    let typescript = write_file(&outside, "side.ts", "export const side = 1;\n");
    let ctx = configured_context(&root);
    configure_fake_scope_lsp(&ctx);

    let data = inspect_tool_call_outside(
        &ctx,
        json!({
            "id": "inspect-external-ts-and-rust",
            "command": "inspect",
            "sections": "diagnostics",
            "scope": [rust, typescript],
        }),
    );
    assert_eq!(data["success"], true, "{data:#}");
    assert_eq!(data["scope_files"], 2, "{data:#}");
    assert_eq!(
        ctx.lsp().active_server_keys(),
        vec![ServerKey {
            kind: ServerKind::TypeScript(None),
            root: crate::helpers::canonicalize_like_product(&outside),
        }],
        "{data:#}"
    );
}

#[test]
fn scoped_diagnostics_explains_external_python_workspace() {
    let (_temp, root) = fixture_project();
    let outside = root.with_file_name("sibling-checkout");
    write_file(&outside, "pyproject.toml", "[project]\nname = \"side\"\n");
    let python = write_file(&outside, "side.py", "side = 1\n");
    let ctx = configured_context(&root);
    let data = inspect_tool_call_outside(
        &ctx,
        json!({
            "id": "inspect-external-python",
            "command": "inspect",
            "sections": "diagnostics",
            "scope": python,
        }),
    );
    assert_eq!(data["inspect_terminal"], "partial", "{data:#}");
    let text = data["text"].as_str().expect("rendered diagnostics");
    assert_eq!(text.lines().next(), Some("PARTIAL: Python wasn't checked for errors (outside this session's project folder; AFT runs the Python checker only inside it)."), "{text}");
    assert!(
        text.contains("- Python errors: 1 file; outside this session's project folder."),
        "{text}"
    );
    assert!(!text.contains("no project file"), "{text}");
}

const SWIFT_TESTS_SCOPE: &str = "../sibling-checkout/DerivedData/WatchReplay/Tests";
const SWIFT_FILE_SCOPE: &str = "../sibling-checkout/DerivedData/WatchReplay/Tests/Mutex.swift";

fn ignored_sibling_swift_package() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let (temp, root) = fixture_project();
    write_file(&root, "README.md", "# Session project\n");
    let sibling = root.with_file_name("sibling-checkout");
    write_file(&sibling, ".gitignore", "/DerivedData/\n");
    let package = sibling.join("DerivedData/WatchReplay");
    write_file(
        &package,
        "Package.swift",
        "// swift-tools-version: 5.9\nimport PackageDescription\n\
         let package = Package(name: \"WatchReplay\", targets: [\n\
         .testTarget(name: \"WatchReplayTests\", path: \"Tests\")])\n",
    );
    let swift = write_file(
        &package,
        "Tests/Mutex.swift",
        "import XCTest\nfinal class MutexTests: XCTestCase { func testMutex() {} }\n",
    );
    for args in [
        &["init", "--quiet"][..],
        &[
            "check-ignore",
            "--quiet",
            "DerivedData/WatchReplay/Tests/Mutex.swift",
        ],
    ] {
        let mut git = std::process::Command::new("git");
        crate::test_helpers::apply_hermetic_git_env(git.current_dir(&sibling));
        let output = git.args(args).output().expect("run fixture git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }
    let swift = crate::helpers::canonicalize_like_product(&swift);
    (temp, root, swift)
}

fn swift_report_missed_budget(response: &Value, swift: &str) -> bool {
    response["success"] == true
        && response["inspect_terminal"] == "partial"
        && response["complete"] == false
        && response["gaps"].as_array().is_some_and(|gaps| {
            matches!(gaps.as_slice(), [gap] if gap["kind"] == "uncovered_file"
                && gap["file"] == swift
                && gap["cause"]["producer"] == "sourcekit-lsp"
                && gap["cause"]["reason"]
                    == "no diagnostics for the current file content arrived in time; retry aft_inspect")
        })
}

#[test]
fn scoped_diagnostics_retries_a_late_swift_report_in_ignored_sibling_directory() {
    use lsp_types::request::HoverRequest;
    use lsp_types::{HoverParams, Position, TextDocumentIdentifier, TextDocumentPositionParams};

    let (_temp, root, swift) = ignored_sibling_swift_package();
    let ready = root.join("held-swift-publish");
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    {
        let mut lsp = ctx.lsp();
        lsp.override_binary(ServerKind::SourceKit, fake_server_path());
        lsp.set_extra_env("AFT_FAKE_LSP_OPEN_BURST_READY", ready.to_str().unwrap());
        lsp.set_extra_env("AFT_FAKE_LSP_OPEN_BURST_COUNT", "1");
    }

    let mut attempts = 0;
    let (response, retried) = inspect_retrying_once_if(
        || {
            attempts += 1;
            if attempts == 2 {
                // The fake withholds didOpen's report until a hover releases it.
                // Release it only after the first inspect returns the budget gap.
                assert!(ready.is_file(), "the fake must have received didOpen");
                let config = ctx.config().clone();
                ctx.lsp()
                    .client_for_file_mut(&swift, &config)
                    .expect("running Swift checker")
                    .send_request::<HoverRequest>(HoverParams {
                        text_document_position_params: TextDocumentPositionParams::new(
                            TextDocumentIdentifier::new(file_uri(&swift).parse().unwrap()),
                            Position::new(0, 0),
                        ),
                        work_done_progress_params: Default::default(),
                    })
                    .expect("release the held Swift report");
            }
            inspect_tool_call_outside(
                &ctx,
                json!({
                    "id": format!("inspect-swift-directory-{attempts}"),
                    "command": "inspect",
                    "sections": "diagnostics",
                    "scope": SWIFT_TESTS_SCOPE,
                }),
            )
        },
        |first| {
            assert_eq!(first["scope_files"], 1, "{first:#}");
            assert_eq!(
                first["text"].as_str().and_then(|text| text.lines().next()),
                Some("PARTIAL: Diagnostics: couldn't confirm the files are current. Retry."),
                "{first:#}"
            );
            swift_report_missed_budget(first, &diagnostic_path(&swift))
        },
    );
    assert!(retried, "expected the exact Swift budget gap: {response:#}");
    assert_eq!(attempts, 2);
    assert_eq!(response["inspect_terminal"], "fresh", "{response:#}");
    assert_eq!(response["scope_files"], 1, "{response:#}");
    assert!(
        diagnostic_messages_for(&response, &diagnostic_path(&swift))
            .iter()
            .any(|message| message == "test diagnostic error"),
        "{response:#}"
    );
}

#[test]
fn scoped_diagnostics_names_swift_in_ignored_sibling_package() {
    if aft::lsp::registry::resolve_lsp_binary("sourcekit-lsp", None, &[]).is_none() {
        eprintln!("SKIP scoped_diagnostics_names_swift_in_ignored_sibling_package: SourceKit-LSP is unavailable");
        return;
    }
    let (_temp, root, swift) = ignored_sibling_swift_package();
    let swift = diagnostic_path(&swift);
    let mut aft = crate::helpers::AftProcess::spawn();
    let configured = aft.send(
        &json!({
            "id": "configure-swift-sibling",
            "command": "configure",
            "harness": "opencode",
            "project_root": root,
            "config": crate::helpers::user_config(json!({
                "indexes": {"trigram": false, "semantic": false, "callgraph": false},
            })),
        })
        .to_string(),
    );
    assert_eq!(configured["success"], true, "{configured:#}");

    let replies = [
        ("swift-tests-directory", SWIFT_TESTS_SCOPE),
        ("swift-test-file", SWIFT_FILE_SCOPE),
    ]
    .map(|(id, scope)| {
        let (response, _) = inspect_retrying_once_if(
            || {
                let response = aft.send(
                    &json!({
                        "id": id,
                        "command": "tool_call",
                        "name": "aft_inspect",
                        "arguments": {"scope": scope, "sections": "diagnostics", "topK": 1},
                    })
                    .to_string(),
                );
                println!("{id}: {}", response["text"].as_str().unwrap_or_default());
                response
            },
            |response| swift_report_missed_budget(response, &swift),
        );
        response
    });
    for response in replies {
        assert_eq!(response["success"], true, "{response:#}");
        assert_eq!(response["scope_files"], 1, "{response:#}");
        let text = response["text"].as_str().expect("rendered diagnostics");
        match response["inspect_terminal"].as_str() {
            Some("partial") => {
                assert_eq!(response["complete"], false, "{response:#}");
                // An unchecked file must read as unknown, never as zero errors.
                assert!(
                    response["summary"]["diagnostics"]["errors"].is_null(),
                    "{response:#}"
                );
                assert!(
                    text.starts_with("PARTIAL: Swift wasn't checked for errors"),
                    "{text}\n{response:#}"
                );
                assert!(
                    response["gaps"].as_array().unwrap().iter().any(|gap| {
                        gap["kind"] == "uncovered_file"
                            && gap["file"] == swift
                            && gap["cause"]["producer"] == "sourcekit-lsp"
                            && gap["cause"]["reason"]
                                .as_str()
                                .is_some_and(|reason| !reason.is_empty())
                    }),
                    "{response:#}"
                );
            }
            Some("fresh") => {
                assert_eq!(response["complete"], true, "{response:#}");
                assert!(
                    text.contains("Diagnostics: checked 1 of 1 scoped file"),
                    "{text}"
                );
            }
            _ => panic!("expected Swift diagnostics or a named gap: {response:#}"),
        }
    }
    assert!(aft.shutdown().success());
}

#[test]
fn scoped_diagnostics_swift_project_markers_explain_why_swift_was_not_checked() {
    let (_temp, root) = fixture_project();
    fs::create_dir(root.with_file_name("Outside.xcodeproj")).unwrap();
    fs::create_dir_all(root.join("xcode/Foo.xcodeproj")).unwrap();
    fs::create_dir_all(root.join("workspace/Foo.xcworkspace")).unwrap();
    write_file(&root, "xcodegen/project.yml", "name: Foo\n");

    let xcode_reason =
        "they belong to an Xcode project; only Swift packages with a Package.swift are checked";
    let scopes = [
        ("xcode", xcode_reason),
        ("workspace", xcode_reason),
        ("xcodegen", xcode_reason),
        (
            "standalone",
            "no project file (such as Package.swift) was found for them",
        ),
    ]
    .map(|(folder, reason)| {
        let scope = format!("{folder}/Sources/App.swift");
        write_file(&root, &scope, "struct App {}\n");
        (folder, scope, reason)
    });
    let ctx = configured_context(&root);
    for (folder, scope, reason) in scopes {
        let response = scoped_diagnostics_inspect(&ctx, folder, &scope);
        assert_eq!(response["inspect_terminal"], "partial", "{response:#}");
        assert!(
            response["summary"]["diagnostics"]["errors"].is_null(),
            "{response:#}"
        );
        let text = response["text"].as_str().expect("rendered diagnostics");
        assert_eq!(
            text.lines().next(),
            Some(format!("PARTIAL: Swift wasn't checked for errors ({reason}).").as_str()),
            "{scope}: {text}"
        );
        let expected = format!("- Swift errors: 1 file; {reason}.");
        assert!(text.lines().any(|line| line == expected), "{scope}: {text}");
    }
}

#[test]
fn scoped_diagnostics_external_directory_without_workspace_marker_counts_unchecked_files() {
    let (_temp, root) = fixture_project();
    let (_external, external_root) = fixture_project();
    let files = [
        write_file(&external_root, "first.ts", "export const first = 1;\n"),
        write_file(&external_root, "second.ts", "export const second = 2;\n"),
    ];
    let ctx = configured_context(&root);
    let response = inspect_outside(
        &ctx,
        json!({
            "id": "inspect-outside-rootless-directory",
            "command": "inspect",
            "sections": ["diagnostics"],
            "scope": external_root,
            "topK": 20,
        }),
    );
    assert_eq!(response["success"], true, "{response:#}");
    assert_eq!(response["scope_files"], 2, "{response:#}");
    assert_eq!(response["complete"], false, "{response:#}");
    assert!(
        response["summary"]["diagnostics"]["errors"].is_null(),
        "{response:#}"
    );
    for file in files {
        let file = crate::helpers::canonicalize_like_product(&file);
        assert!(
            response["gaps"].as_array().unwrap().iter().any(|gap| {
                gap["kind"] == "uncovered_file"
                    && gap["file"] == diagnostic_path(&file)
                    && gap["reason"]
                        .as_str()
                        .is_some_and(|reason| reason.contains("outside_project_root_unverified"))
                    && gap["cause"]["reason"]
                        .as_str()
                        .is_some_and(|reason| reason.contains("no workspace root marker found"))
            }),
            "{response:#}"
        );
    }
}
