use super::{fs, json, offline_aft_with_callgraph, request, AftProcess, Path, Value};

const VALID: &str = "module top;\n  assign a = 1;\nendmodule\n";
const INVALID: &str = "module top;\n  assign a = ;\nendmodule\n";
const UNKNOWN: &str = "Syntax check: unknown (grammar_unavailable); the new file was written, but its syntax could not be confirmed.";

fn tool(aft: &mut AftProcess, name: &str, args: Value) -> Value {
    let reply = request(aft, name, args, false);
    assert_eq!(reply["success"], true, "{name}: {reply:#}");
    reply
}

fn add_patch(files: &[(&str, &str)]) -> String {
    let mut patch = String::from("*** Begin Patch\n");
    for (path, content) in files {
        patch.push_str(&format!("*** Add File: {path}\n"));
        for line in content.lines() {
            patch.push_str(&format!("+{line}\n"));
        }
    }
    patch.push_str("*** End Patch");
    patch
}

fn patch_metadata<'a>(reply: &'a Value, path: &str) -> &'a Value {
    reply["metadata"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["relativePath"] == path)
        .unwrap_or_else(|| panic!("missing {path}: {reply:#}"))
}

fn stage_grammar(storage: &Path, language: &str, artifact: &Path) {
    let entry = aft::grammar::manifest(language).unwrap();
    let folder = storage.join("grammars");
    fs::create_dir_all(&folder).unwrap();
    fs::copy(artifact, folder.join(format!("{}.wasm", entry.sha256))).unwrap();
}

#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the published artifact"]
fn cached_systemverilog_write_edit_and_patch_syntax() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let artifact = std::env::var_os("AFT_TEST_SYSTEMVERILOG_WASM").unwrap();
    stage_grammar(storage.path(), "systemverilog", Path::new(&artifact));
    let mut aft = offline_aft_with_callgraph(root.path(), storage.path(), false);

    for (path, content, valid) in [("good.sv", VALID, true), ("bad.sv", INVALID, false)] {
        let reply = tool(&mut aft, "write", json!({"path":path,"content":content}));
        assert_eq!(reply["syntax_valid"], valid, "{reply:#}");
        assert_eq!(
            reply["syntax_error_line"].as_u64(),
            (!valid).then_some(2),
            "{reply:#}"
        );
        assert_eq!(fs::read_to_string(root.path().join(path)).unwrap(), content);
    }

    for (path, old, new, valid) in [
        ("bad.sv", "assign a = ;", "assign a = 1;", true),
        ("good.sv", "assign a = 1;", "assign a = ;", false),
    ] {
        let reply = tool(
            &mut aft,
            "edit",
            json!({"path":path,"oldString":old,"newString":new}),
        );
        assert_eq!(reply["syntax_valid"], valid, "{reply:#}");
        assert_eq!(fs::read_to_string(root.path().join(path)).unwrap(), VALID);
    }

    let replacement = "module top;\n  assign a = 2;\nendmodule";
    for (content, valid) in [(replacement, true), (INVALID.trim_end(), false)] {
        let reply = tool(
            &mut aft,
            "edit",
            json!({"path":"good.sv","symbol":"top","content":content}),
        );
        assert_eq!(reply["syntax_valid"], valid, "{reply:#}");
        assert_eq!(
            fs::read_to_string(root.path().join("good.sv")).unwrap(),
            format!("{replacement}\n")
        );
    }

    let patch = add_patch(&[("patch-good.sv", VALID), ("patch-bad.sv", INVALID)]);
    let reply = tool(&mut aft, "apply_patch", json!({"patchText":patch}));
    let good = patch_metadata(&reply, "patch-good.sv");
    assert!(
        good.get("syntax_error_line").is_none() && good.get("syntax_skipped_reason").is_none(),
        "{reply:#}"
    );
    assert_eq!(
        patch_metadata(&reply, "patch-bad.sv")["syntax_error_line"],
        2,
        "{reply:#}"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("patch-bad.sv")).unwrap(),
        INVALID
    );

    for (path, content, valid) in [
        ("design.v", VALID, Some(true)),
        ("design.vh", INVALID, Some(false)),
        ("proof.v", "Theorem t : True. Proof. exact I. Qed.\n", None),
        ("header.vh", "// module fake; endmodule\n", None),
    ] {
        let reply = tool(&mut aft, "write", json!({"path":path,"content":content}));
        assert_eq!(reply["syntax_valid"].as_bool(), valid, "{path}: {reply:#}");
        assert!(
            reply.get("syntax_skipped_reason").is_none(),
            "{path}: {reply:#}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn missing_systemverilog_grammar_reports_unknown_syntax() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let mut aft = offline_aft_with_callgraph(root.path(), storage.path(), false);

    for (name, args) in [
        ("write", json!({"path":"written.sv","content":VALID})),
        ("edit", json!({"path":"appended.sv","appendContent":VALID})),
    ] {
        let reply = tool(&mut aft, name, args);
        assert!(reply["syntax_valid"].is_null(), "{reply:#}");
        assert_eq!(
            reply["syntax_skipped_reason"], "grammar_unavailable",
            "{reply:#}"
        );
        assert!(reply.to_string().contains(UNKNOWN), "{reply:#}");
    }

    for (name, args) in [
        ("write", json!({"path":"written.sv","content":INVALID})),
        (
            "edit",
            json!({"path":"appended.sv","oldString":"assign a = 1;","newString":"assign a = ;"}),
        ),
        (
            "edit",
            json!({"path":"appended.sv","appendContent":"// still unchecked\n"}),
        ),
        (
            "edit",
            json!({"path":"appended.sv","edits":[
                {"oldString":"assign a = ;","newString":"assign a = 1;"},
                {"oldString":"still unchecked","newString":"kept unchecked"}
            ]}),
        ),
    ] {
        let reply = tool(&mut aft, name, args);
        assert!(reply.get("syntax_valid").is_none(), "{reply:#}");
        assert_eq!(
            reply["syntax_skipped_reason"], "grammar_unavailable",
            "{reply:#}"
        );
        assert!(!reply.to_string().contains(UNKNOWN), "{reply:#}");
    }

    let patch = add_patch(&[("patched.sv", INVALID)]);
    let reply = tool(&mut aft, "apply_patch", json!({"patchText":patch}));
    let file = patch_metadata(&reply, "patched.sv");
    assert_eq!(
        file["syntax_skipped_reason"], "grammar_unavailable",
        "{reply:#}"
    );
    assert!(file.get("syntax_error_line").is_none(), "{reply:#}");
    assert!(
        reply["text"].as_str().unwrap().ends_with(UNKNOWN),
        "{reply:#}"
    );
    assert!(aft.shutdown().success());
}

#[test]
fn cached_luau_write_checks_syntax() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let entry = aft::grammar::manifest("luau").unwrap();
    let artifact = super::super::test_helpers::manifest_dir()
        .join("tests/fixtures/grammars")
        .join(format!("{}.wasm", entry.sha256));
    stage_grammar(storage.path(), "luau", &artifact);
    let mut aft = offline_aft_with_callgraph(root.path(), storage.path(), false);
    let reply = tool(
        &mut aft,
        "write",
        json!({"path":"typed.luau","content":"local answer: number = 42\n"}),
    );
    assert_eq!(reply["syntax_valid"], true, "{reply:#}");
    assert!(aft.shutdown().success());
}
