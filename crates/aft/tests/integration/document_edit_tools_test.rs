use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use super::{configure_grep, office, word, xlsx_with_omitted_tail, AftProcess, R, RELS, W};

const NAME: &str = "notes.docx";

fn send(aft: &mut AftProcess, request: Value) -> Value {
    aft.send(&request.to_string())
}

fn ok(aft: &mut AftProcess, request: Value) -> Value {
    let response = send(aft, request);
    assert_eq!(response["success"], true, "{response}");
    response
}

fn read(aft: &mut AftProcess) -> Value {
    ok(
        aft,
        json!({"id":"read-document", "command":"read", "file":NAME}),
    )
}

fn batch(edits: Value) -> Value {
    json!({"id":"batch-document", "command":"batch", "file":NAME, "edits": edits, "diff":true})
}

#[test]
fn document_edit_deletes_the_addressed_duplicate_paragraph() {
    use std::io::{Cursor, Read};

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(NAME);
    let original = office(
        "wordprocessingml.document",
        &format!(
            r#"<w:document xmlns:w="{W}"><w:body>
        <w:p><w:r><w:t>Start</w:t></w:r></w:p>
        <w:p><w:r><w:rPr><w:b/></w:rPr><w:t>Signed</w:t></w:r></w:p>
        <w:p><w:r><w:rPr><w:i/></w:rPr><w:t>Signed</w:t></w:r></w:p>
        <w:p><w:r><w:t>End</w:t></w:r></w:p></w:body></w:document>"#
        ),
        &[],
    );
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    let patch =
        format!("*** Begin Patch\n*** Update File: {NAME}\n@@\n Start\n-Signed\n*** End Patch");
    for request in [
        json!({"id":"duplicate-edit", "command":"tool_call", "name":"edit", "arguments":{"path":NAME, "edits":[{"oldString":"Start\nSigned\n", "newString":"Start\n"}]}}),
        json!({"id":"duplicate-patch", "command":"apply_patch", "patch_text":patch}),
        json!(null),
    ] {
        fs::write(&path, &original).unwrap();
        if request.is_null() {
            configure_hashline(&mut aft, root.path());
            let (tag, line) = tags(&mut aft, "Signed");
            ok(
                &mut aft,
                json!({"id":"duplicate-tagged", "command":"hashline_edit", "patch":format!("[{NAME}#{tag}]\nCUT {line}")}),
            );
        } else {
            ok(&mut aft, request);
        }
        let mut archive = zip::ZipArchive::new(Cursor::new(fs::read(&path).unwrap())).unwrap();
        let mut xml = String::new();
        archive
            .by_name("content/main.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        assert!(
            xml.contains("<w:i/></w:rPr><w:t>Signed</w:t>") && !xml.contains("<w:b/>"),
            "{xml}"
        );
    }
}

#[test]
fn document_edit_refuses_a_workbook_with_omitted_rows() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("long.xlsx");
    let original = xlsx_with_omitted_tail();
    fs::write(&path, &original).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    let reply = send(
        &mut aft,
        json!({"id":"edit-long-workbook", "command":"tool_call", "name":"edit", "arguments":{"path":"long.xlsx", "edits":[{"oldString":"| 1 | grey |", "newString":"| 1 | green |"}]}}),
    );
    assert_eq!(reply["success"], false, "{reply}");
    assert!(reply.to_string().contains("AFT shows only the first 20,000 rows of a sheet in this workbook, so it can't change it safely. Change it in Excel."), "{reply}");
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn document_edit_batch_append_and_checkpoint_round_trip() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(NAME);
    let original = word();
    fs::write(&path, &original).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    let cache_root = aft.cache_dir().join("aft");
    ok(
        &mut aft,
        json!({"id":"checkpoint-document", "command":"checkpoint", "name":"document", "files":[path]}),
    );

    let edit = ok(
        &mut aft,
        json!({"id":"edit-document", "command":"tool_call", "name":"edit",
        "arguments":{"path":NAME, "edits":[{"oldString":"violet", "newString":"silver"}]}}),
    );
    let saved = fs::read(&path).unwrap();
    assert_ne!(saved, original);
    let cached = aft_documents::DocumentReader::global()
        .known(
            &cache_root,
            aft_documents::Format::Word,
            &aft_store::ContentKey::of(&saved),
        )
        .expect("the edit must publish the reading before any other tool opens the new version")
        .unwrap();
    assert!(cached.text.contains("A silver compass."));
    assert!(
        edit["metadata"]["diff"]
            .as_str()
            .unwrap()
            .contains("+A silver compass."),
        "{edit}"
    );
    assert!(edit.get("syntax_valid").is_none(), "{edit}");
    assert_eq!(edit["document_places"][0]["place"], "Field notes", "{edit}");
    let text = edit["text"].as_str().unwrap_or_else(|| panic!("{edit}"));
    assert!(
        text.contains("+A silver compass.") && text.contains("Field notes"),
        "{text}"
    );
    assert!(read(&mut aft)["content"]
        .as_str()
        .unwrap()
        .contains("A silver compass."));

    ok(
        &mut aft,
        json!({"id":"append-document", "command":"edit_match", "file":NAME,
        "op":"append", "appendContent":"The compass is mine.\n"}),
    );
    assert!(read(&mut aft)["content"]
        .as_str()
        .unwrap()
        .contains("The compass is mine."));

    ok(
        &mut aft,
        batch(json!([{"match":"The compass is mine.\n", "replacement":""}])),
    );
    assert!(!read(&mut aft)["content"]
        .as_str()
        .unwrap()
        .contains("The compass is mine."));
    ok(
        &mut aft,
        json!({"id":"restore-document", "command":"restore_checkpoint", "name":"document"}),
    );
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn document_edit_mixed_patch_and_undo_preserve_original_bytes() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(NAME);
    let text = root.path().join("side.txt");
    let original = word();
    fs::write(&path, &original).unwrap();
    #[cfg(target_os = "macos")]
    let created = {
        use std::os::darwin::fs::FileTimesExt;
        use std::time::{Duration, UNIX_EPOCH};
        let date = UNIX_EPOCH + Duration::from_secs(1_234_567_890);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_created(date))
            .unwrap();
        date
    };
    fs::write(&text, "before\n").unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);

    let patch = "*** Begin Patch\n*** Update File: notes.docx\n@@\n-A violet compass.\n+A gold compass.\n+A new paragraph.\n*** Update File: side.txt\n@@\n-before\n+after\n*** End Patch";
    let preview = ok(
        &mut aft,
        json!({"id":"preview-document", "command":"apply_patch", "patch_text":patch, "preview":true}),
    );
    assert!(
        preview["preview_diff"]
            .as_str()
            .unwrap()
            .contains("+A gold compass."),
        "{preview}"
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    let applied = ok(
        &mut aft,
        json!({"id":"patch-document", "command":"apply_patch", "patch_text":patch}),
    );
    assert_eq!(applied["complete"], true, "{applied}");
    assert!(applied["metadata"]["diff"]
        .as_str()
        .unwrap()
        .contains("+A new paragraph."));
    assert_eq!(fs::read_to_string(&text).unwrap(), "after\n");
    #[cfg(target_os = "macos")]
    assert_eq!(fs::metadata(&path).unwrap().created().unwrap(), created);
    let added = fs::read(&path).unwrap();
    ok(
        &mut aft,
        json!({"id":"patch-remove-paragraph", "command":"apply_patch",
        "patch_text":"*** Begin Patch\n*** Update File: notes.docx\n@@\n-A new paragraph.\n*** End Patch"}),
    );
    assert!(!read(&mut aft)["content"]
        .as_str()
        .unwrap()
        .contains("A new paragraph."));
    ok(
        &mut aft,
        json!({"id":"undo-remove-paragraph", "command":"undo"}),
    );
    assert_eq!(fs::read(&path).unwrap(), added);
    ok(&mut aft, json!({"id":"undo-document", "command":"undo"}));
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(fs::read_to_string(&text).unwrap(), "before\n");
    #[cfg(target_os = "macos")]
    assert_eq!(fs::metadata(&path).unwrap().created().unwrap(), created);
}

#[test]
fn document_edit_refuses_open_word_and_generated_heading_marks() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(NAME);
    let original = word();
    fs::write(&path, &original).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    let lock = root.path().join("~$tes.docx");
    fs::write(&lock, "").unwrap();
    let response = send(
        &mut aft,
        batch(json!([{"match":"violet", "replacement":"gold"}])),
    );
    assert_eq!(response["success"], false, "{response}");
    assert!(
        response
            .to_string()
            .contains("notes.docx is open in Word. Close it there first"),
        "{response}"
    );
    fs::remove_file(lock).unwrap();
    let response = send(
        &mut aft,
        batch(json!([{"match":"# Field notes", "replacement":"Field notes"}])),
    );
    assert_eq!(response["success"], false, "{response}");
    assert!(
        response
            .to_string()
            .contains("in front of an existing heading"),
        "{response}"
    );
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn document_edit_obeys_closed_paths_and_refuses_plain_writers() {
    let root = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(root.path()).unwrap_or_else(|error| panic!("{error}"));
    let document = root.join(NAME);
    fs::write(&document, word()).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, &root, false, &[&document]);
    let denied = send(
        &mut aft,
        batch(json!([{"match":"violet", "replacement":"gold"}])),
    );
    assert_eq!(denied["success"], false, "{denied}");
    assert!(!denied.to_string().contains("Field notes"), "{denied}");
    assert_eq!(fs::read(&document).unwrap(), word());

    configure_grep(&mut aft, &root, false, &[]);
    for mut request in [
        json!({"command":"write", "file":NAME, "content":"text"}),
        json!({"command":"edit_symbol", "file":NAME, "symbol":"Field notes", "operation":"replace", "content":"text"}),
        json!({"command":"ast_replace", "paths":[NAME], "lang":"typescript", "pattern":"$NAME", "rewrite":"text"}),
    ] {
        request["id"] = json!("unsupported-document-mode");
        let response = send(&mut aft, request);
        assert_eq!(response["success"], false, "{response}");
        assert!(
            response.to_string().contains("Use edit or patch"),
            "{response}"
        );
    }
    let created = send(
        &mut aft,
        json!({"id":"new-document", "command":"write", "file":"new.docx", "content":"text"}),
    );
    assert_eq!(created["success"], false, "{created}");
    assert!(!root.join("new.docx").exists());
    assert_eq!(fs::read(document).unwrap(), word());
}

#[test]
fn document_edit_proved_renumbering_appears_in_text_and_metadata() {
    let root = tempfile::tempdir().unwrap();
    let item = |value| {
        format!("<w:p><w:pPr><w:numPr><w:ilvl w:val='0'/><w:numId w:val='2'/></w:numPr></w:pPr><w:r><w:t>{value}</w:t></w:r></w:p>")
    };
    let body = [item("first"), item("second"), item("third")].concat();
    let related = format!("<Relationships xmlns='{RELS}'><Relationship Id='list' Type='{R}/numbering' Target='numbering.xml'/></Relationships>");
    let numbering = format!("<w:numbering xmlns:w='{W}'><w:abstractNum w:abstractNumId='1'><w:lvl w:ilvl='0'><w:start w:val='1'/><w:numFmt w:val='decimal'/><w:lvlText w:val='%1.'/></w:lvl></w:abstractNum><w:num w:numId='2'><w:abstractNumId w:val='1'/></w:num></w:numbering>");
    let original = office(
        "wordprocessingml.document",
        &format!("<w:document xmlns:w='{W}'><w:body>{body}</w:body></w:document>"),
        &[
            ("content/_rels/main.xml.rels", &related),
            ("content/numbering.xml", &numbering),
        ],
    );
    fs::write(root.path().join(NAME), original).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    let edited = ok(
        &mut aft,
        json!({"id":"renumber-document", "command":"tool_call", "name":"edit",
        "arguments":{"path":NAME, "edits":[{"oldString":"2. second", "newString":"9. inserted\n2. second"}]}}),
    );
    let patch = edited["metadata"]["diff"]
        .as_str()
        .unwrap_or_else(|| panic!("{edited}"));
    assert!(
        patch.contains("+2. inserted") && patch.contains("+3. second"),
        "{patch}"
    );
    assert!(!patch.contains("9. inserted"), "{patch}");
    assert_eq!(
        edited["document_edit_notes"][0]["ListNumbersChanged"]["count"], 2,
        "{edited}"
    );
    let note = edited["document_notes"][0]
        .as_str()
        .unwrap_or_else(|| panic!("{edited}"));
    let text = edited["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{edited}"));
    assert!(
        text.contains(note) && text.contains(patch.trim_end()),
        "{text}"
    );
}

#[test]
fn document_edit_worker_keeps_successful_patch_hunks_after_document_refusal() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(NAME);
    fs::write(&path, word()).unwrap();
    fs::write(root.path().join("side.txt"), "before\n").unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    let patch = "*** Begin Patch\n*** Update File: side.txt\n@@\n-before\n+after\n*** Update File: notes.docx\n@@\n-# Field notes\n+Field notes\n*** End Patch";
    let applied = ok(
        &mut aft,
        json!({"id":"worker-patch-document", "command":"apply_patch", "patch_text":patch, "worker_session":true}),
    );
    assert_eq!(applied["partial"], true, "{applied}");
    assert!(applied
        .to_string()
        .contains("in front of an existing heading"));
    assert_eq!(
        fs::read_to_string(root.path().join("side.txt")).unwrap(),
        "after\n"
    );
    assert_eq!(fs::read(&path).unwrap(), word());

    let mut request = batch(json!([{"match":"violet", "replacement":"gold"}]));
    request["worker_session"] = json!(true);
    ok(&mut aft, request);
    assert!(read(&mut aft)["content"]
        .as_str()
        .unwrap()
        .contains("A gold compass."));
}

fn configure_hashline(aft: &mut AftProcess, root: &Path) {
    ok(
        aft,
        json!({"id":"document-hashline-mode", "command":"configure",
        "harness":"opencode", "project_root":root, "edit_slot_survives":true,
        "config":crate::test_helpers::user_config(json!({"edit_mode":"hashline",
            "indexes":{"trigram":false,"semantic":false,"callgraph":false}}))}),
    );
}

fn tags(aft: &mut AftProcess, text: &str) -> (String, usize) {
    let response = read(aft);
    let tag = response["hashline_tag"]
        .as_str()
        .unwrap_or_else(|| panic!("{response}"))
        .to_owned();
    let row = response["content"]
        .as_str()
        .unwrap()
        .lines()
        .find(|line| line.ends_with(text))
        .unwrap();
    let number: String = row
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    (tag, number.parse().unwrap_or_else(|_| panic!("{row}")))
}

#[test]
fn document_edit_hashline_rejects_stale_container_even_with_same_text() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(NAME);
    fs::write(&path, word()).unwrap();
    let mut aft = AftProcess::spawn();
    configure_hashline(&mut aft, root.path());
    let (old_tag, line) = tags(&mut aft, "A violet compass.");
    // The title and body project to the same lines; only the package changed.
    let saved = office(
        "wordprocessingml.document",
        &format!(
            r#"<w:document xmlns:w="{W}"><w:body>
        <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>Field notes</w:t></w:r></w:p>
        <w:p><w:r><w:t>A violet compass.</w:t></w:r></w:p></w:body></w:document>"#
        ),
        &[("custom/test.xml", "<saved />")],
    );
    fs::write(&path, &saved).unwrap();
    let edit = |tag: &str| {
        json!({"id":"tagged-document-edit", "command":"hashline_edit",
        "patch":format!("[{NAME}#{tag}]\nPUT {line}:\n+A gold compass.")})
    };
    let stale = send(&mut aft, edit(&old_tag));
    assert_eq!(stale["success"], false, "{stale}");
    assert!(
        stale.to_string().contains("changed since the tagged read"),
        "{stale}"
    );
    assert_eq!(fs::read(&path).unwrap(), saved);

    let (tag, _) = tags(&mut aft, "A violet compass.");
    let edited = ok(&mut aft, edit(&tag));
    assert!(edited.to_string().contains("A gold compass."), "{edited}");
    let file = &edited["metadata"]["files"][0];
    assert_eq!(
        file["document_edits"][0]["document_places"][0]["place"], "Field notes",
        "{edited}"
    );
    assert!(file["patch"].as_str().unwrap().contains("+A gold compass."));
    assert!(read(&mut aft)["content"]
        .as_str()
        .unwrap()
        .contains("A gold compass."));
    let replaced = fs::read(&path).unwrap();
    let (tag, line) = tags(&mut aft, "A gold compass.");
    ok(
        &mut aft,
        json!({"id":"tagged-document-insert", "command":"hashline_edit",
        "patch":format!("[{NAME}#{tag}]\nPUT >{line}:\n+A new paragraph.")}),
    );
    let added = fs::read(&path).unwrap();
    let (tag, line) = tags(&mut aft, "A new paragraph.");
    ok(
        &mut aft,
        json!({"id":"tagged-document-cut", "command":"hashline_edit",
        "patch":format!("[{NAME}#{tag}]\nCUT {line}")}),
    );
    assert!(!read(&mut aft)["content"]
        .as_str()
        .unwrap()
        .contains("A new paragraph."));
    ok(&mut aft, json!({"id":"undo-tagged-cut", "command":"undo"}));
    assert_eq!(fs::read(&path).unwrap(), added);
    ok(
        &mut aft,
        json!({"id":"undo-tagged-insert", "command":"undo"}),
    );
    assert_eq!(fs::read(&path).unwrap(), replaced);
    ok(
        &mut aft,
        json!({"id":"undo-tagged-document", "command":"undo"}),
    );
    assert_eq!(fs::read(path).unwrap(), saved);
}
