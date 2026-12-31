use super::*;

const C: &str = "int add(int left, int right) {\n    return left + right;\n}\n";
const C_PATTERN: &str = "int $NAME($$$PARAMS) { $$$BODY }";
const CPP: &str = "int measure() {\n    return 42;\n}\n";
const CPP_PATTERN: &str = "int $NAME() { return 42; }";
const ZIG: &str = "const answer = 41;\n\nfn greet(name: []const u8) void {\n    _ = name;\n}\n";
const ZIG_PATTERN: &str = "fn $NAME(name: []const u8) void { $$$ }";

fn tool_call(aft: &mut AftProcess, name: &str, arguments: Value) -> Value {
    send(
        aft,
        json!({
            "id": format!("{name}-{}", arguments["lang"]),
            "command": "tool_call",
            "name": name,
            "arguments": arguments,
        }),
    )
}

#[test]
fn ast_tool_languages_in_manifest_match_native_dispatch() {
    use subc_protocol::manifest::ProviderRole;

    const PUBLISHED_LANGUAGES: &str = concat!(
        "typescript, tsx, javascript, python, rust, go, c, cpp, cuda, metal, zig, ",
        "csharp, solidity, scss, vue, json, java, ruby, kotlin, swift, php, lua, ",
        "perl, pascal, r, groovy, objc, nix, systemverilog",
    );
    let project = setup_project(&[("sample.c", C)]);
    let mut aft = AftProcess::spawn();
    configure(&mut aft, project.path());
    let reply = tool_call(
        &mut aft,
        "ast_search",
        json!({"pattern": C_PATTERN, "lang": "not-a-language", "paths": ["sample.c"]}),
    );
    assert_eq!(reply["code"], "invalid_request", "{reply:#}");
    let (_, languages) = reply["message"]
        .as_str()
        .and_then(|message| message.split_once("Supported: "))
        .expect("the native reply names the supported languages");
    assert_eq!(languages, PUBLISHED_LANGUAGES);
    let expected = json!(PUBLISHED_LANGUAGES.split(", ").collect::<Vec<_>>());

    let manifest = aft_subc::subc::manifest::build_manifest();
    let tools = manifest
        .provides
        .iter()
        .find_map(|role| match role {
            ProviderRole::ToolProvider { tools, .. } => Some(tools),
            _ => None,
        })
        .expect("manifest advertises a tool provider");
    for name in ["ast_search", "ast_replace"] {
        let tool = tools
            .iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("manifest is missing {name}"));
        assert_eq!(
            tool.schema["properties"]["lang"]["enum"], expected,
            "{name}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn ast_tool_languages_find_patterns() {
    let cases = [
        ("c", "sample.c", C, C_PATTERN, "$NAME", "add"),
        ("cpp", "sample.cpp", CPP, CPP_PATTERN, "$NAME", "measure"),
        ("zig", "sample.zig", ZIG, ZIG_PATTERN, "$NAME", "greet"),
        (
            "csharp",
            "Sample.cs",
            "class C { void F() { bar(a); } }",
            "bar($X)",
            "$X",
            "a",
        ),
        (
            "solidity",
            "Sample.sol",
            "contract C { function f() public { bar(a); } }",
            "contract $X { $$$ }",
            "$X",
            "C",
        ),
        (
            "scss",
            "sample.scss",
            ".a { color: red; }",
            "color: $X;",
            "$X",
            "red",
        ),
        (
            "vue",
            "Sample.vue",
            "<template><p>a</p></template>",
            "<p>$X</p>",
            "$X",
            "a",
        ),
        (
            "json",
            "sample.json",
            "{\"k\": [true]}",
            "[$X]",
            "$X",
            "true",
        ),
        (
            "java",
            "Sample.java",
            "class C { void F() { bar(a); } }",
            "bar($X)",
            "$X",
            "a",
        ),
        ("ruby", "sample.rb", "bar(a)", "bar($X)", "$X", "a"),
        (
            "kotlin",
            "sample.kt",
            "fun f() { bar(a) }",
            "bar($X)",
            "$X",
            "a",
        ),
        (
            "swift",
            "Sample.swift",
            "func f() { bar(a) }",
            "bar($X)",
            "$X",
            "a",
        ),
        (
            "php",
            "sample.php",
            "<?php\nbar(A);\n",
            "bar($X)",
            "$X",
            "A",
        ),
        ("lua", "sample.lua", "bar(a)", "bar($X)", "$X", "a"),
        ("perl", "sample.pl", "bar(1);", "bar($X)", "$X", "1"),
        ("groovy", "sample.groovy", "bar(a)", "bar($X)", "$X", "a"),
    ];
    let files: Vec<_> = cases
        .iter()
        .map(|&(_, file, source, ..)| (file, source))
        .collect();
    let project = setup_project(&files);
    let mut aft = AftProcess::spawn();
    configure(&mut aft, project.path());

    for (lang, file, _, pattern, capture, expected) in cases {
        let reply = tool_call(
            &mut aft,
            "ast_search",
            json!({"pattern": pattern, "lang": lang, "paths": [file]}),
        );
        assert_eq!(reply["success"], true, "{lang}: {reply:#}");
        assert_eq!(reply["files_searched"], 1, "{lang}: {reply:#}");
        assert_eq!(reply["total_matches"], 1, "{lang}: {reply:#}");
        assert_eq!(
            reply["matches"][0]["meta_variables"][capture], expected,
            "{lang}: {reply:#}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn ast_tool_languages_preview_without_writing() {
    let project = setup_project(&[("sample.c", C), ("sample.cpp", CPP), ("sample.zig", ZIG)]);
    let mut aft = AftProcess::spawn();
    configure(&mut aft, project.path());

    for (lang, file, source, pattern, rewrite, changed) in [
        (
            "c",
            "sample.c",
            C,
            C_PATTERN,
            "long $NAME($$$PARAMS) { $$$BODY }",
            "+long add(int left, int right)",
        ),
        (
            "cpp",
            "sample.cpp",
            CPP,
            CPP_PATTERN,
            "long $NAME() { return 42; }",
            "+long measure()",
        ),
        (
            "zig",
            "sample.zig",
            ZIG,
            "fn greet(name: []const u8) void { _ = name; }",
            "pub fn greet(name: []const u8) void { _ = name; }",
            "+pub fn greet(name: []const u8) void",
        ),
    ] {
        let reply = tool_call(
            &mut aft,
            "ast_replace",
            json!({"pattern": pattern, "rewrite": rewrite, "lang": lang, "paths": [file], "dryRun": true}),
        );
        assert_eq!(reply["success"], true, "{lang}: {reply:#}");
        assert_eq!(reply["dry_run"], true, "{lang}: {reply:#}");
        assert_eq!(reply["total_replacements"], 1, "{lang}: {reply:#}");
        let diff = file_result(&reply, file)["diff"]
            .as_str()
            .expect("preview diff");
        assert!(diff.contains(changed), "{lang}: {diff}");
        assert_eq!(
            read_file(project.path(), file),
            source,
            "{lang}: preview wrote to disk"
        );
    }
    assert!(aft.shutdown().success());
}
