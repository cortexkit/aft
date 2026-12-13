use super::{ask, context, json, write, Path};

const SHADER: &str = include_str!("hlsl_fixture.hlsl");
const CHILD_ROOT: &str = "AFT_TEST_HLSL_CHILD_ROOT";

fn in_child(name: &str, check: fn(&Path)) {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        check(Path::new(&root));
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let production = crate::grammar::production_manifest("hlsl").expect("production HLSL entry");
    let manifest = json!({"grammars": [{
        "language": production.language,
        "extensions": production.extensions,
        "grammar_repository": production.grammar_repository,
        "grammar_commit": production.grammar_commit,
        "abi": production.abi,
        "license": production.license,
        "sha256": production.sha256,
        "size": production.size,
        "url": format!("https://example.invalid/{}.wasm", production.sha256),
    }]});
    let manifest_path = write(
        &root,
        "manifest.json",
        serde_json::to_vec(&manifest).unwrap(),
    );
    let full_name = format!("{}::{name}", module_path!().split_once("::").unwrap().1);
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &full_name, "--include-ignored", "--nocapture"])
        .env(CHILD_ROOT, &root)
        .env("AFT_TEST_GRAMMAR_MANIFEST", manifest_path)
        .env_remove("AFT_TEST_GRAMMAR_STORAGE")
        .env_remove("AFT_TEST_GRAMMAR_QUERIES")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success() && stdout.contains("1 passed"),
        "{full_name}\n{stdout}\n{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(feature = "wasm-grammars")]
#[test]
fn hlsl_files_outline_reports_unavailable_grammar() {
    in_child("hlsl_files_outline_reports_unavailable_grammar", |temp| {
        let project = temp.join("project");
        let shader = write(&project, "test.hlsl", SHADER);
        let header = write(&project, "shared.hlsli", SHADER);
        let ctx = context(&project, &temp.join("storage"));
        let outline = ask(&ctx, "outline", json!({"file": project, "files": true}));
        assert!(outline.success, "{:?}", outline.data);
        assert_eq!(outline.data["complete"], false, "{:?}", outline.data);
        for path in [shader, header] {
            assert!(
                outline.data["gaps"].as_array().is_some_and(|gaps| {
                    gaps.iter().any(|gap| {
                        gap["path"] == json!(path) && gap["code"] == "grammar_unavailable"
                    })
                }),
                "{:?}",
                outline.data
            );
        }
    });
}

#[cfg(feature = "wasm-grammars")]
#[test]
#[ignore = "requires the verified HLSL artifact via AFT_TEST_HLSL_WASM"]
fn hlsl_outline_and_zoom_with_a_staged_grammar() {
    in_child("hlsl_outline_and_zoom_with_a_staged_grammar", |temp| {
        let project = temp.join("project");
        let shader = write(&project, "test.hlsl", SHADER);
        let header = write(
            &project,
            "shared.hlsli",
            "tbuffer Palette { float4 swatches[4]; };\n",
        );
        let ctx = context(&project, &temp.join("storage"));
        crate::grammar::configure(&ctx.config());
        let manifest = crate::grammar::manifest("hlsl").unwrap();
        let artifact = std::env::var_os("AFT_TEST_HLSL_WASM").expect("verified HLSL WASM path");
        let wasm = std::fs::read(artifact).expect("read verified HLSL WASM");
        crate::grammar::test_seams::publish_verified_artifact(
            &crate::root_cache::cache_root(&ctx.config()),
            manifest,
            &wasm,
        )
        .unwrap();
        // Test the commands with a ready grammar, without timing its cold compilation.
        crate::grammar::registry("hlsl").unwrap().stored().unwrap();

        let written = ask(&ctx, "write", json!({"file":"copy.hlsl", "content":SHADER}));
        assert!(written.success, "{:?}", written.data);
        assert_eq!(written.data["syntax_valid"], true, "{:?}", written.data);

        let outline = ask(&ctx, "outline", json!({"file": shader}));
        assert!(outline.success, "{:?}", outline.data);
        let text = outline.data["text"].as_str().unwrap();
        for symbol in [
            "Color",
            "Fragment",
            "Scene",
            "tint",
            "exposure",
            "Lighting",
            "applyTint",
            "shade",
        ] {
            assert!(text.contains(symbol), "missing {symbol}:\n{text}");
        }

        let header_outline = ask(&ctx, "outline", json!({"file": header}));
        assert!(header_outline.success, "{:?}", header_outline.data);
        let text = header_outline.data["text"].as_str().unwrap();
        assert!(
            text.contains("Palette") && text.contains("swatches"),
            "{text}"
        );

        let files = ask(&ctx, "outline", json!({"file": project, "files": true}));
        assert!(files.success, "{:?}", files.data);
        assert_eq!(files.data["complete"], true, "{:?}", files.data);
        for (name, path) in [("test.hlsl", &shader), ("shared.hlsli", &header)] {
            let rows = files.data["files"].as_array().unwrap();
            let row = rows.iter().find(|row| row["path"] == name).unwrap();
            assert!(
                row["symbols"].as_u64().is_some_and(|count| count > 0),
                "{row}"
            );
            // The manifest uses normalized paths, while the fixture's
            // canonical root has a verbatim prefix on Windows.
            let expected = crate::path_identity::normalize_path(path);
            assert!(
                files.data["content_files"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(expected)),
                "missing {expected:?} in {:?}",
                files.data
            );
        }

        let zoom = ask(
            &ctx,
            "zoom",
            json!({"file": shader, "symbol": "shade", "context_lines": 0}),
        );
        assert!(zoom.success, "{:?}", zoom.data);
        assert_eq!(zoom.data["content"], "Color shade(Fragment fragment) : SV_Target {\n    return Lighting::applyTint(fragment.color);\n}");
    });
}

#[cfg(not(feature = "wasm-grammars"))]
#[test]
fn hlsl_unsupported_reply_without_wasm_grammars() {
    in_child("hlsl_unsupported_reply_without_wasm_grammars", |temp| {
        let project = temp.join("project");
        let shader = write(&project, "test.hlsl", SHADER);
        let header = write(&project, "shared.hlsli", SHADER);
        let storage = temp.join("storage");
        let ctx = context(&project, &storage);
        for file in [shader, header] {
            let outline = ask(&ctx, "outline", json!({"file": file}));
            let zoom = ask(&ctx, "zoom", json!({"file": file, "symbol": "shade"}));
            for response in [outline, zoom] {
                assert_eq!(response.data["code"], "grammar_unavailable");
                assert_eq!(response.data["state"], "support_disabled");
                assert_eq!(response.data["complete"], false);
                assert_eq!(response.data["path"], json!(file));
                assert!(response.data["message"]
                    .as_str()
                    .unwrap()
                    .contains("HLSL files"));
            }
        }
        assert!(!crate::root_cache::cache_root(&ctx.config())
            .join("grammars")
            .exists());
    });
}
