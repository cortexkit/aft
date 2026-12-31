use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use super::{configure_grep, office, word, AftProcess, W};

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
fn document_edit_batch_append_and_checkpoint_round_trip() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(NAME);
    let original = word();
    fs::write(&path, &original).unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    ok(
        &mut aft,
        json!({"id":"checkpoint-document", "command":"checkpoint", "name":"document", "files":[path]}),
    );

    let edit = ok(
        &mut aft,
        batch(json!([{"match":"violet", "replacement":"silver"}])),
    );
    assert_ne!(fs::read(&path).unwrap(), original);
    assert!(
        edit["metadata"]["diff"]
            .as_str()
            .unwrap()
            .contains("+A silver compass."),
        "{edit}"
    );
    assert!(edit.get("syntax_valid").is_none(), "{edit}");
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
        json!({"id":"preview-document", "command":"apply_patch", "patch":patch, "preview":true}),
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
        json!({"id":"patch-document", "command":"apply_patch", "patch":patch}),
    );
    assert_eq!(applied["complete"], true, "{applied}");
    assert!(applied["metadata"]["diff"]
        .as_str()
        .unwrap()
        .contains("+A new paragraph."));
    assert_eq!(fs::read_to_string(&text).unwrap(), "after\n");
    #[cfg(target_os = "macos")]
    assert_eq!(fs::metadata(&path).unwrap().created().unwrap(), created);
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

fn configure_hashline(aft: &mut AftProcess, root: &Path) {
    ok(
        aft,
        json!({"id":"document-hashline-mode", "command":"configure",
        "harness":"opencode", "project_root":root, "edit_slot_survives":true,
        "config":crate::test_helpers::user_config(json!({"edit_mode":"hashline",
            "indexes":{"trigram":false,"semantic":false,"callgraph":false}}))}),
    );
}

fn tags(aft: &mut AftProcess) -> (String, usize) {
    let response = read(aft);
    let tag = response["hashline_tag"]
        .as_str()
        .unwrap_or_else(|| panic!("{response}"))
        .to_owned();
    let row = response["content"]
        .as_str()
        .unwrap()
        .lines()
        .find(|line| line.ends_with("A violet compass."))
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
    let (old_tag, line) = tags(&mut aft);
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

    let (tag, _) = tags(&mut aft);
    let edited = ok(&mut aft, edit(&tag));
    assert!(edited.to_string().contains("A gold compass."), "{edited}");
    assert!(read(&mut aft)["content"]
        .as_str()
        .unwrap()
        .contains("A gold compass."));
    ok(
        &mut aft,
        json!({"id":"undo-tagged-document", "command":"undo"}),
    );
    assert_eq!(fs::read(path).unwrap(), saved);
}
