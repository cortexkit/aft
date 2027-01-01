use std::fs;

use aft_documents::{DocumentReader, Format};
use aft_store::ContentKey;
use serde_json::{json, Value};

use super::{configure_grep, grep, zip, AftProcess};

fn odf(kind: &str, body: &str, encryption: &str) -> Vec<u8> {
    let mime = format!("application/vnd.oasis.opendocument.{kind}");
    let manifest = format!(
        r#"<m:manifest xmlns:m="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"><m:file-entry m:full-path="/" m:media-type="{mime}"/><m:file-entry m:full-path="content.xml" m:media-type="text/xml">{encryption}</m:file-entry></m:manifest>"#
    );
    let kind = kind.trim_end_matches("-template");
    let content = format!(
        r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"><office:body><office:{kind}>{body}</office:{kind}></office:body></office:document-content>"#
    );
    zip(&[
        ("mimetype", &mime),
        ("META-INF/manifest.xml", &manifest),
        ("content.xml", &content),
    ])
}

fn send(aft: &mut AftProcess, request: Value) -> Value {
    aft.send(&request.to_string())
}

fn listed<'a>(folder: &'a Value, name: &str) -> &'a Value {
    folder["files"]
        .as_array()
        .and_then(|files| files.iter().find(|file| file["path"] == name))
        .unwrap_or_else(|| panic!("missing {name}: {folder}"))
}

#[test]
fn odf_tools_read_outline_zoom_grep_search_and_keep_text() {
    let root = tempfile::tempdir().unwrap();
    // The temporary folder can have a shortened name (`AFT-CI~1`) on Windows.
    let directory = &aft::path_identity::canonicalize_normalized(root.path());
    assert!(std::process::Command::new("git")
        .args(["init", "--quiet"])
        .arg(directory)
        .status()
        .unwrap()
        .success());
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, directory, false, &[]);
    let text = odf(
        "text-template",
        "<text:h text:outline-level='2'>Field notes</text:h><text:p>Violet compass.</text:p>",
        "",
    );
    let slides = odf("presentation-template", "<draw:page draw:name='Milestones'><draw:frame><draw:text-box><text:p>Silver astrolabe.</text:p></draw:text-box></draw:frame></draw:page>", "");
    for (name, bytes, wire_format, label, selector, phrase) in [
        (
            "notes.ott",
            text,
            "open_text",
            "OpenDocument text",
            "Field notes",
            "Violet compass",
        ),
        (
            "slides.otp",
            slides,
            "open_presentation",
            "OpenDocument presentation",
            "slide 1",
            "Silver astrolabe",
        ),
    ] {
        let path = directory.join(name);
        fs::write(&path, &bytes).unwrap();
        let folder = send(
            &mut aft,
            json!({"id":"odf-folder", "command":"outline", "directory":directory, "files":true}),
        );
        let cold = listed(&folder, name);
        assert_eq!(cold["language"], label, "{folder}");
        assert_eq!(cold["document"]["format"], wire_format, "{folder}");
        assert!(cold["document"]["parts"].is_null(), "{folder}");
        let read = send(
            &mut aft,
            json!({"id":"odf-read", "command":"read", "file":path}),
        );
        assert_eq!(read["kind"], "document", "{read}");
        assert_eq!(read["format"], wire_format, "{read}");
        assert!(read["content"].as_str().unwrap().contains(phrase), "{read}");
        let outline = send(
            &mut aft,
            json!({"id":"odf-outline", "command":"outline", "file":path}),
        );
        assert_eq!(outline["kind"], "document", "{outline}");
        assert!(
            outline["text"].as_str().unwrap().contains(selector),
            "{outline}"
        );
        let zoom = send(
            &mut aft,
            json!({"id":"odf-zoom", "command":"zoom", "file":path, "symbols":selector}),
        );
        assert!(zoom["content"].as_str().unwrap().contains(phrase), "{zoom}");

        let implicit = grep(&mut aft, phrase, json!({}));
        assert_eq!(implicit["total_matches"], 0, "{implicit}");
        let literal = grep(&mut aft, phrase, json!({"include":"*.{ott,otp}"}));
        assert_eq!(literal["total_matches"], 1, "{literal}");
        assert_eq!(literal["matches"][0]["place"], selector, "{literal}");
        let ranked = send(
            &mut aft,
            json!({"id":"odf-search","command":"semantic_search", "path":path,"query":phrase}),
        );
        assert_eq!(ranked["results"][0]["lane"], "document", "{ranked}");
        assert_eq!(ranked["results"][0]["place"], selector, "{ranked}");

        let format = Format::from_name(&path).unwrap();
        let cache = aft.cache_dir().join("aft");
        let key = ContentKey::of(&bytes);
        let saved = DocumentReader::global()
            .known(&cache, format, &key)
            .unwrap()
            .unwrap();
        assert!(saved.text.contains(phrase));
        let mut list = aft_index::document_list::DocumentList::default();
        let root = directory.canonicalize().unwrap();
        let stamp = aft_base::native_stat::NativeStat::read(&path).unwrap();
        if stamp.reuse_supported {
            list.insert(
                name.into(),
                stamp,
                aft_index::document_list::DocumentIdentity::from_content(format, key, None),
            );
            list.publish(&cache, &root).unwrap();
            let folder = send(
                &mut aft,
                json!({"id":"odf-listed", "command":"outline", "directory":directory, "files":true}),
            );
            let expected = if name.ends_with("ott") {
                "1 heading"
            } else {
                "1 slide"
            };
            let saved = listed(&folder, name);
            assert_eq!(
                saved["language"],
                format!("{label}, {expected}"),
                "{folder}"
            );
            assert_eq!(saved["document"]["parts"], 1, "{folder}");
        }

        let renamed = directory.join("no-document-extension");
        fs::write(&renamed, &bytes).unwrap();
        let read = send(
            &mut aft,
            json!({"id":"odf-sniff", "command":"read", "file":renamed}),
        );
        assert_eq!(read["format"], wire_format, "{read}");
        let outline = send(
            &mut aft,
            json!({"id":"odf-sniff-outline", "command":"outline", "file":renamed}),
        );
        assert_eq!(outline["kind"], "document", "{outline}");
        let zoom = send(
            &mut aft,
            json!({"id":"odf-sniff-zoom", "command":"zoom", "file":renamed, "symbols":selector}),
        );
        assert!(zoom["content"].as_str().unwrap().contains(phrase), "{zoom}");
    }
}

#[test]
fn odf_tools_refuse_to_overwrite_and_report_unreadable_packages() {
    let root = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    for (name, kind) in [("notes.odt", "text"), ("slides.odp", "presentation")] {
        let path = root.path().join(name);
        let original = odf(kind, "", "");
        fs::write(&path, &original).unwrap();
        let patch =
            format!("*** Begin Patch\n*** Update File: {name}\n@@\n-old\n+new\n*** End Patch");
        for request in [
            json!({"id":"odf-write", "command":"write", "file":path, "content":"replacement"}),
            json!({"id":"odf-edit", "command":"tool_call", "name":"edit", "arguments":{"path":name,"edits":[{"oldString":"old","newString":"new"}]}}),
            json!({"id":"odf-patch", "command":"apply_patch", "patch_text":patch}),
        ] {
            let response = send(&mut aft, request);
            assert_eq!(response["success"], false, "{response}");
            assert!(
                response
                    .to_string()
                    .contains("AFT can read this file, but not change it yet."),
                "{response}"
            );
            assert_eq!(fs::read(&path).unwrap(), original);
        }
        for (bytes, problem) in [
            (
                odf(kind, "", "<m:encryption-data/>"),
                "The file is protected with a password",
            ),
            (original[..90].to_vec(), "The file is damaged or incomplete"),
        ] {
            fs::write(&path, bytes).unwrap();
            let response = send(
                &mut aft,
                json!({"id":"odf-refused", "command":"read", "file":path}),
            );
            assert!(response.to_string().contains(problem), "{response}");
        }
    }
    for ending in ["odt", "ott", "odp", "otp"] {
        let target = root.path().join(format!("new.{ending}"));
        let response = send(
            &mut aft,
            json!({"id":"odf-new","command":"write","file":target,"content":"not a document"}),
        );
        assert_eq!(response["success"], false, "{response}");
        assert!(
            response
                .to_string()
                .contains("AFT can't create this kind of document from plain text."),
            "{response}"
        );
        assert!(!target.exists());
    }
}
