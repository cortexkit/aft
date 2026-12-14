use super::*;

const ASSIGN: &str = "assign $LHS = $RHS;";
const EXAMPLE: &str = r#"module example;
  // assign comment = 0;
  logic [7:0] _NAME;
  logic [3:0] other;
  assign _NAME = a + b;
  assign other = 0;
  initial begin
    $display("assign string = 0; $NAME");
    $write("literal");
    $finish;
  end
endmodule
"#;

#[test]
fn systemverilog_ast_grep_missing_grammar_is_not_a_zero_match() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    fs::write(root.path().join("example.sv"), EXAMPLE).unwrap();
    let mut aft = offline_aft(root.path(), storage.path());
    for (name, args) in [
        (
            "ast_search",
            json!({"pattern":ASSIGN,"lang":"systemverilog"}),
        ),
        (
            "ast_replace",
            json!({"pattern":ASSIGN,"rewrite":"assign $LHS = 0;","lang":"systemverilog","dryRun":true}),
        ),
    ] {
        let reply = request(&mut aft, name, args, false);
        assert_eq!(reply["code"], "grammar_unavailable", "{reply:#}");
        assert_eq!(reply["complete"], false, "{reply:#}");
    }
}

#[test]
fn systemverilog_ast_grep_deadline_is_not_a_zero_match() {
    let ctx = aft_tools::tools_test_support::test_context(
        Box::new(aft::parser::TreeSitterProvider::new()),
        aft::config::Config::default(),
    );
    let request = serde_json::from_value(json!({
        "id": "deadline", "command": "ast_search", "lang": "systemverilog", "pattern": ASSIGN,
    }))
    .unwrap();
    let response =
        aft::parser::downloaded::with_hdl_parse_deadline_for_test(Duration::ZERO, || {
            aft::commands::ast_search::handle_ast_search(&request, &ctx)
        });
    let reply = serde_json::to_value(response).unwrap();
    assert_eq!(reply["code"], "analysis_timeout", "{reply}");
    assert_eq!(reply["complete"], false, "{reply}");
}

#[cfg(feature = "wasm-grammars")]
#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the published artifact"]
fn systemverilog_ast_grep_search_captures_literals_and_discloses_skips() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    install_systemverilog_fixture(storage.path());
    fs::write(root.path().join("example.v"), EXAMPLE).unwrap();
    fs::write(
        root.path().join("proof.v"),
        "Theorem not_hdl : True. Proof. exact I. Qed.",
    )
    .unwrap();
    fs::write(
        root.path().join("too-big.svh"),
        vec![b' '; 4 * 1024 * 1024 + 1],
    )
    .unwrap();
    let mut aft = offline_aft(root.path(), storage.path());
    let search = |aft: &mut AftProcess, pattern: &str| {
        request(
            aft,
            "ast_search",
            json!({"pattern":pattern,"lang":"systemverilog"}),
            true,
        )
    };
    let reply = search(&mut aft, ASSIGN);
    assert_eq!(reply["success"], true, "{reply:#}");
    assert_eq!(reply["files_searched"], 1, "{reply:#}");
    assert_eq!(reply["total_matches"], 2, "{reply:#}");
    assert_eq!(reply["complete"], false, "{reply:#}");
    assert_eq!(
        reply["skipped_files"].as_array().unwrap().len(),
        1,
        "{reply:#}"
    );
    assert_eq!(
        reply["skipped_files"][0]["code"], "file_too_large",
        "{reply:#}"
    );
    let matches = reply["matches"].as_array().unwrap();
    let assign = matches
        .iter()
        .find(|row| row["meta_variables"]["$LHS"] == "_NAME")
        .unwrap();
    assert_eq!(assign["meta_variables"]["$RHS"], "a + b", "{reply:#}");

    let declaration = search(&mut aft, "logic [7:0] $NAME;");
    assert_eq!(declaration["total_matches"], 1, "{declaration:#}");
    assert_eq!(
        declaration["matches"][0]["meta_variables"]["$NAME"], "_NAME",
        "{declaration:#}"
    );
    let literal = search(&mut aft, "assign _NAME = $RHS;");
    assert_eq!(literal["total_matches"], 1, "{literal:#}");
    assert_eq!(
        literal["matches"][0]["text"], "assign _NAME = a + b;",
        "{literal:#}"
    );
    let task = search(&mut aft, "$display($ARG);");
    assert_eq!(task["total_matches"], 1, "{task:#}");
    assert_eq!(
        task["matches"][0]["meta_variables"]["$ARG"], "\"assign string = 0; $NAME\"",
        "{task:#}"
    );

    let multi = search(&mut aft, "assign _NAME = 1; assign other = 0;");
    assert_eq!(multi["code"], "invalid_pattern", "{multi:#}");
}

#[cfg(feature = "wasm-grammars")]
#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the published artifact"]
fn systemverilog_ast_grep_replace_preflights_exact_bytes_and_can_undo() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    install_systemverilog_fixture(storage.path());
    let file = root.path().join("example.sv");
    fs::write(&file, EXAMPLE).unwrap();
    let mut aft = offline_aft(root.path(), storage.path());
    let replace = |aft: &mut AftProcess, rewrite: &str, dry: bool| {
        request(
            aft,
            "ast_replace",
            json!({"pattern":"$display($ARG);","rewrite":rewrite,"lang":"systemverilog","paths":[file],"dryRun":dry}),
            true,
        )
    };
    let valid = r#"$display("$LITERAL", $ARG); $finish;"#;
    let preview = replace(&mut aft, valid, true);
    assert_eq!(preview["success"], true, "{preview:#}");
    assert_eq!(preview["files"][0]["syntax_valid"], true, "{preview:#}");
    assert!(preview["files"][0]["diff"]
        .as_str()
        .unwrap()
        .contains("$display(\"$LITERAL\""));
    assert_eq!(fs::read_to_string(&file).unwrap(), EXAMPLE);
    for dry in [true, false] {
        let invalid = replace(&mut aft, "$display(\"unterminated);", dry);
        assert_eq!(invalid["code"], "invalid_rewrite", "{invalid:#}");
        assert_eq!(fs::read_to_string(&file).unwrap(), EXAMPLE);
    }
    let applied = replace(&mut aft, valid, false);
    assert_eq!(applied["success"], true, "{applied:#}");
    assert_eq!(applied["total_replacements"], 1, "{applied:#}");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        EXAMPLE.replace(
            "$display(\"assign string = 0; $NAME\");",
            "$display(\"$LITERAL\", \"assign string = 0; $NAME\"); $finish;",
        )
    );
    let undo = aft.send(&json!({"id":"unit-undo","command":"undo","path":file}).to_string());
    assert_eq!(undo["success"], true, "{undo:#}");
    assert_eq!(fs::read_to_string(&file).unwrap(), EXAMPLE);
}
