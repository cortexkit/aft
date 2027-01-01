use super::*;

use serde_json::json;

use crate::config::Config;
use crate::hashline::integration::RegistrationRequest;
use crate::protocol::DEFAULT_SESSION_ID;

fn fixture(mut config: Config) -> (tempfile::TempDir, PathBuf, AppContext) {
    let temp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(temp.path()).unwrap();
    config.project_root = Some(root.clone());
    let ctx = crate::test_context(crate::context::default_language_provider_factory(), config);
    let registration = ctx.hashline_bindings().register(
        &root,
        DEFAULT_SESSION_ID.to_string(),
        RegistrationRequest {
            configured_enabled: true,
            edit_slot_survives: true,
            read_slot_survives: true,
        },
    );
    assert!(registration.effective);
    (temp, root, ctx)
}

fn request(command: &str, params: Value) -> RawRequest {
    RawRequest {
        id: format!("hashline-{command}"),
        command: command.to_string(),
        session_id: None,
        lsp_hints: None,
        params,
    }
}

fn tag(ctx: &AppContext, path: &Path) -> String {
    let file = path.file_name().unwrap().to_str().unwrap();
    let req = request("read", json!({"file":path,"_hashline_requested_path":file}));
    let response = crate::commands::read::handle_read(&req, ctx);
    response.data["hashline_tag"].as_str().unwrap().to_string()
}

fn executable(root: &Path, tool: &str, script: &str) {
    let bin = root.join("node_modules/.bin");
    fs::create_dir_all(&bin).unwrap();
    crate::executable_cache::write_executable(&bin.join(tool), script.as_bytes()).unwrap();
}

fn formatting_config() -> Config {
    Config {
        format_on_edit: true,
        formatter: [
            ("typescript".into(), "prettier".into()),
            ("python".into(), "none".into()),
        ]
        .into(),
        ..Config::default()
    }
}

#[test]
fn hashline_post_write_reports_invalid_syntax_without_rolling_back() {
    let (_temp, root, ctx) = fixture(Config {
        format_on_edit: false,
        ..Config::default()
    });
    let code = root.join("a.ts");
    let prose = root.join("b.txt");
    fs::write(&code, "let value = 1;\n").unwrap();
    fs::write(&prose, "before\n").unwrap();
    let a = tag(&ctx, &code);
    let b = tag(&ctx, &prose);
    let response = handle_edit(
        &request(
            "hashline_edit",
            json!({"patch":format!(
                "[a.ts#{a}]\nPUT 1:\n+let value = ;\n[b.txt#{b}]\nPUT 1:\n+after"
            )}),
        ),
        &ctx,
    );
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["syntax_valid"], false, "{response:?}");
    let files = response.data["metadata"]["files"].as_array().unwrap();
    assert_eq!(files[0]["syntax_valid"], false, "{response:?}");
    assert!(files[1].get("syntax_valid").is_none(), "{response:?}");
    let output = response.data["output"].as_str().unwrap();
    assert!(
        output.contains("invalid syntax in a.ts. The change was kept."),
        "{output}"
    );
    assert_eq!(fs::read_to_string(&code).unwrap(), "let value = ;\n");
    assert_eq!(fs::read_to_string(&prose).unwrap(), "after\n");
}

#[test]
fn hashline_post_write_formats_all_written_files_but_respects_none() {
    let (_temp, root, ctx) = fixture(formatting_config());
    executable(
        &root,
        "prettier",
        "#!/bin/sh\nsed '/^$/d'\nprintf '// formatted\\n'\n",
    );
    let path_a = root.join("a.ts");
    let path_b = root.join("b.ts");
    let path_c = root.join("c.py");
    for path in [&path_a, &path_b] {
        fs::write(path, "let value = 1;\n").unwrap();
    }
    fs::write(&path_c, "value = 1\n").unwrap();
    let a = tag(&ctx, &path_a);
    let b = tag(&ctx, &path_b);
    let c = tag(&ctx, &path_c);
    let response = handle_edit(
        &request(
            "hashline_edit",
            json!({"patch":format!(
                "[a.ts#{a}]\nPUT 1:\n+let value = 2;\n[b.ts#{b}]\nPUT 1:\n+let value = 3;\nMV moved.ts\n[c.py#{c}]\nPUT 1:\n+value = 4"
            )}),
        ),
        &ctx,
    );
    assert!(response.success, "{response:?}");
    assert_eq!(
        fs::read_to_string(&path_a).unwrap(),
        "let value = 2;\n// formatted\n"
    );
    assert!(!path_b.exists());
    assert_eq!(
        fs::read_to_string(root.join("moved.ts")).unwrap(),
        "let value = 3;\n// formatted\n"
    );
    assert_eq!(fs::read_to_string(&path_c).unwrap(), "value = 4\n");
    let files = response.data["metadata"]["files"].as_array().unwrap();
    for name in ["a.ts", "moved.ts", "c.py"] {
        let file = files
            .iter()
            .find(|file| file["relativePath"] == name)
            .unwrap();
        assert_eq!(file["formatted"], name != "c.py", "{file}");
        if name == "c.py" {
            assert_eq!(file["format_skipped_reason"], "no_formatter_configured");
        }
    }
}

#[test]
fn hashline_post_write_keeps_the_edit_when_the_formatter_is_missing() {
    let (_temp, root, ctx) = fixture(formatting_config());
    // The local executable wins discovery, but its interpreter does not exist.
    executable(&root, "prettier", "#!/no-such-aft-test-interpreter\n");
    let path = root.join("a.ts");
    fs::write(&path, "let value = 1;\n").unwrap();
    let a = tag(&ctx, &path);
    let resp = handle_edit(
        &request(
            "hashline_edit",
            json!({"patch":format!("[a.ts#{a}]\nPUT 1:\n+let value = 2;")}),
        ),
        &ctx,
    );
    assert!(resp.success, "{resp:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "let value = 2;\n");
    assert_eq!(
        resp.data["classifications"][0]["format_skipped_reason"], "formatter_not_installed",
        "{resp:?}"
    );
    assert!(resp.data["final_tags"][0]["tag"].is_string(), "{resp:?}");
}

#[test]
fn hashline_post_write_does_not_claim_saves_before_or_after_formatting() {
    let (_temp, root, ctx) = fixture(formatting_config());
    executable(
        &root,
        "prettier",
        r#"#!/bin/sh
case "$2" in
  *a.ts) printf 'let B_SAVED = 3;\n' > b.ts ;;
  *c.ts) printf 'let A_SAVED = 3;\n' > a.ts ;;
esac
sed '/^$/d'
printf '// formatter result\n'
"#,
    );
    let path_a = root.join("a.ts");
    let path_b = root.join("b.ts");
    let path_c = root.join("c.ts");
    for path in [&path_a, &path_b, &path_c] {
        fs::write(path, "let value = 1;\n").unwrap();
    }
    let a = tag(&ctx, &path_a);
    let b = tag(&ctx, &path_b);
    let c = tag(&ctx, &path_c);
    let response = handle_edit(
        &request(
            "hashline_edit",
            json!({"patch":format!(
                "[a.ts#{a}]\nPUT 1:\n+let value = 2;\n[b.ts#{b}]\nPUT 1:\n+let value = 2;\n[c.ts#{c}]\nPUT 1:\n+let value = 2;"
            )}),
        ),
        &ctx,
    );
    assert!(response.success, "{response:?}");
    assert_eq!(fs::read_to_string(&path_a).unwrap(), "let A_SAVED = 3;\n");
    assert_eq!(fs::read_to_string(&path_b).unwrap(), "let B_SAVED = 3;\n");
    assert_eq!(
        fs::read_to_string(&path_c).unwrap(),
        "let value = 2;\n// formatter result\n"
    );
    let tags = response.data["final_tags"].as_array().unwrap();
    assert_eq!(tags.len(), 1, "{response:?}");
    assert_eq!(tags[0]["requested_path"], "c.ts");
    let output = response.data["output"].as_str().unwrap();
    assert!(output.contains("a.ts changed after the edit"), "{output}");
    assert!(
        output.contains("b.ts changed before it could be formatted"),
        "{output}"
    );
    let diff = response.data["metadata"]["diff"].as_str().unwrap();
    for absent in ["a.ts", "b.ts", "A_SAVED", "B_SAVED"] {
        assert!(!diff.contains(absent), "{diff}");
    }
}

#[test]
fn hashline_post_write_batches_full_validation_and_respects_call_override() {
    for (setting, override_arg) in [("full", None), ("off", Some("full")), ("full", Some("off"))] {
        let (_temp, root, ctx) = fixture(Config {
            validate_on_edit: Some(setting.into()),
            checker: [("typescript".into(), "tsc".into())].into(),
            ..Config::default()
        });
        fs::write(root.join("tsconfig.json"), "{}").unwrap();
        executable(
            &root,
            "tsc",
            r#"#!/bin/sh
if [ "$1" = '--version' ]; then echo 'Version 5.0.0'; exit 0; fi
test "$(cat a.ts)" = 'let value = 2;' || exit 3
test "$(cat b.ts)" = 'let value = 3;' || exit 4
echo invocation >> checker-invocations
printf 'a.ts(1,1): error TS1234: synthetic type error\n'
exit 2
"#,
        );
        let path_a = root.join("a.ts");
        let path_b = root.join("b.ts");
        fs::write(&path_a, "let value = 1;\n").unwrap();
        fs::write(&path_b, "let value = 1;\n").unwrap();
        let a = tag(&ctx, &path_a);
        let b = tag(&ctx, &path_b);
        let mut params = json!({"patch":format!("[a.ts#{a}]\nPUT 1:\n+let value = 2;\n[b.ts#{b}]\nPUT 1:\n+let value = 3;")});
        if let Some(value) = override_arg {
            params["validate"] = json!(value);
        }
        let response = handle_edit(&request("hashline_edit", params), &ctx);
        assert!(response.success, "{response:?}");
        let entries = response.data["metadata"]["files"].as_array().unwrap();
        if override_arg != Some("off") {
            assert_eq!(
                fs::read_to_string(root.join("checker-invocations")).unwrap(),
                "invocation\n",
                "{response:?}"
            );
            assert_eq!(
                entries[0]["validation_errors"][0]["message"], "TS1234: synthetic type error",
                "{response:?}"
            );
            assert!(response.data["output"]
                .as_str()
                .unwrap()
                .contains("type check: 1 error in 1 of 2 files (tsc)"));
        } else {
            assert!(!root.join("checker-invocations").exists());
            assert!(entries[0].get("validation_errors").is_none());
        }
    }
}
