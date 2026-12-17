use super::*;

const ASSIGN: &str = "assign $LHS = $RHS;";
const HEADER_WIRE: &str = "wire ready;\n";
const HEADER_TYPE: &str = "`define WIDTH 4\ntypedef logic [`WIDTH-1:0] ready_t;\n";
const COQ_PROOF: &str = "Theorem not_hdl : True. Proof. exact I. Qed.";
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

#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the published artifact"]
fn systemverilog_ast_grep_search_matches_declaration_only_headers() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    install_systemverilog_fixture(storage.path());
    let mut aft = offline_aft(root.path(), storage.path());
    for (name, source, pattern, expected) in [
        ("signals.vh", HEADER_WIRE, "wire $NAME;", "ready"),
        (
            "types.svh",
            HEADER_TYPE,
            "typedef logic [`WIDTH-1:0] $NAME;",
            "ready_t",
        ),
    ] {
        let file = root.path().join(name);
        fs::write(&file, source).unwrap();
        let reply = request(
            &mut aft,
            "ast_search",
            json!({"pattern":pattern,"lang":"systemverilog","paths":[file]}),
            true,
        );
        assert_eq!(reply["success"], true, "{reply:#}");
        assert_eq!(reply["complete"], true, "{reply:#}");
        assert_eq!(reply["files_searched"], 1, "{reply:#}");
        assert_eq!(reply["total_matches"], 1, "{reply:#}");
        assert_eq!(reply["matches"][0]["meta_variables"]["$NAME"], expected);
    }
}

#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the published artifact"]
fn systemverilog_ast_grep_replace_updates_declaration_only_headers() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    install_systemverilog_fixture(storage.path());
    let vh = root.path().join("signals.vh");
    let svh = root.path().join("signals.svh");
    let coq = root.path().join("proof.v");
    for file in [&vh, &svh] {
        fs::write(file, HEADER_WIRE).unwrap();
    }
    fs::write(&coq, COQ_PROOF).unwrap();
    let mut aft = offline_aft(root.path(), storage.path());
    let replace = |aft: &mut AftProcess, rewrite: &str| {
        request(
            aft,
            "ast_replace",
            json!({"pattern":"wire $NAME;","rewrite":rewrite,"lang":"systemverilog","dryRun":false}),
            true,
        )
    };
    let invalid = replace(&mut aft, "wire [;");
    assert_eq!(invalid["code"], "invalid_rewrite", "{invalid:#}");
    assert_eq!(invalid["invalid_files"].as_array().unwrap().len(), 2);
    for file in [&vh, &svh] {
        assert_eq!(fs::read_to_string(file).unwrap(), HEADER_WIRE);
    }

    let reply = replace(&mut aft, "wire renamed;");
    assert_eq!(reply["success"], true, "{reply:#}");
    assert_eq!(reply["files_searched"], 2, "{reply:#}");
    assert_eq!(reply["total_replacements"], 2, "{reply:#}");
    for file in [&vh, &svh] {
        assert_eq!(fs::read_to_string(file).unwrap(), "wire renamed;\n");
    }
    assert_eq!(fs::read_to_string(&coq).unwrap(), COQ_PROOF);
}

#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the published artifact"]
fn systemverilog_ast_grep_unparseable_header_is_a_gap_and_blocks_replacement() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    install_systemverilog_fixture(storage.path());
    let valid = root.path().join("example.sv");
    fs::write(&valid, EXAMPLE).unwrap();
    fs::write(root.path().join("broken.vh"), "wire [;").unwrap();
    let mut aft = offline_aft(root.path(), storage.path());
    let search = request(
        &mut aft,
        "ast_search",
        json!({"pattern":ASSIGN,"lang":"systemverilog"}),
        true,
    );
    assert_eq!(search["success"], true, "{search:#}");
    assert_eq!(search["complete"], false, "{search:#}");
    assert_eq!(search["total_matches"], 2, "{search:#}");
    assert_parse_gap(&search["skipped_files"]);

    let replace = request(
        &mut aft,
        "ast_replace",
        json!({"pattern":ASSIGN,"rewrite":"assign $LHS = 1;","lang":"systemverilog","dryRun":false}),
        true,
    );
    assert_eq!(replace["code"], "incomplete_analysis", "{replace:#}");
    assert_eq!(replace["complete"], false, "{replace:#}");
    assert_eq!(replace["rolled_back"], true, "{replace:#}");
    assert_parse_gap(&replace["failed_files"]);
    assert_eq!(fs::read_to_string(&valid).unwrap(), EXAMPLE);
}

fn assert_parse_gap(gaps: &Value) {
    let gaps = gaps.as_array().unwrap();
    assert_eq!(gaps.len(), 1, "{gaps:#?}");
    let gap = &gaps[0];
    let path = Path::new(gap["file"].as_str().unwrap());
    assert_eq!(path.file_name().unwrap(), "broken.vh");
    assert_eq!(gap["reason"], "parse_error", "{gap:#}");
}

#[cfg(feature = "wasm-grammars")]
#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the published artifact"]
fn systemverilog_ast_grep_search_captures_literals_and_discloses_skips() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    install_systemverilog_fixture(storage.path());
    fs::write(root.path().join("example.v"), EXAMPLE).unwrap();
    fs::write(root.path().join("proof.v"), COQ_PROOF).unwrap();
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
