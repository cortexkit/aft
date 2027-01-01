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
fn document_edit_conflict_grouped_undo_refuses_open_word() {
    assert_grouped_restore_refuses_open_word("undo", "~$tes.docx", "Word");
}

#[test]
fn document_edit_conflict_checkpoint_restore_refuses_open_word() {
    assert_grouped_restore_refuses_open_word(
        "restore_checkpoint",
        ".~lock.notes.docx#",
        "LibreOffice",
    );
}

fn assert_grouped_restore_refuses_open_word(command: &str, lock_name: &str, app: &str) {
    let root = tempfile::tempdir().unwrap();
    let document = root.path().join(NAME);
    let side = root.path().join("side.txt");
    let original = word();
    fs::write(&document, &original).unwrap();
    fs::write(&side, "before\n").unwrap();
    let mut aft = AftProcess::spawn();
    configure_grep(&mut aft, root.path(), false, &[]);
    ok(
        &mut aft,
        json!({"id":"checkpoint-document", "command":"checkpoint", "name":"document", "files":[side, document]}),
    );

    let patch = "*** Begin Patch\n*** Update File: side.txt\n@@\n-before\n+after\n*** Update File: notes.docx\n@@\n-A violet compass.\n+A gold compass.\n*** End Patch";
    let applied = ok(
        &mut aft,
        json!({"id":"patch-document", "command":"apply_patch", "patch_text":patch}),
    );
    assert_eq!(applied["complete"], true, "{applied}");
    let saved = fs::read(&document).unwrap();
    assert_ne!(saved, original);

    let lock = root.path().join(lock_name);
    fs::write(&lock, "").unwrap();
    let request = json!({"id":"restore-document", "command":command, "name":"document"});
    let refused = send(&mut aft, request.clone());
    assert_eq!(refused["success"], false, "{refused}");
    assert!(refused.to_string().contains(&format!(
            "{NAME} is open in {app}. Close it there first; otherwise {app} would overwrite the restored version."
        )), "{refused}");
    assert_eq!(fs::read(&document).unwrap(), saved);
    assert_eq!(fs::read_to_string(&side).unwrap(), "after\n");

    fs::remove_file(lock).unwrap();
    ok(&mut aft, request);
    assert_eq!(fs::read(&document).unwrap(), original);
    assert_eq!(fs::read_to_string(&side).unwrap(), "before\n");
}

#[test]
fn document_edit_undo_refuses_an_owner_file_at_install() {
    assert_restore_checks_lock_at_install(false);
}

#[test]
fn document_edit_checkpoint_refuses_an_owner_file_at_install() {
    assert_restore_checks_lock_at_install(true);
}

fn assert_restore_checks_lock_at_install(checkpoint: bool) {
    use aft::commands::{
        checkpoint::handle_checkpoint, restore_checkpoint::handle_restore_checkpoint,
        undo::handle_undo,
    };
    use aft::protocol::{RawRequest, DEFAULT_SESSION_ID};
    use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;
    use std::sync::Arc;

    let root = tempfile::tempdir().unwrap();
    let root_path = root.path().canonicalize().unwrap();
    let document = root_path.join(NAME);
    let original = word();
    let newer = super::word_with_body("Newer text");
    fs::write(&document, &original).unwrap();
    let ctx = aft::context::AppContext::new(
        Box::new(aft::parser::TreeSitterProvider::new()),
        crate::context_storage::isolate(aft::config::Config {
            project_root: Some(root_path.clone()),
            ..Default::default()
        }),
    )
    .with_test_checkpoint_store();
    let request = |json| serde_json::from_value::<RawRequest>(json).unwrap();
    if checkpoint {
        let response = handle_checkpoint(
            &request(json!({
                "id":"checkpoint-document", "command":"checkpoint", "name":"document", "files":[document],
            })),
            &ctx,
        );
        assert!(response.success, "{response:?}");
        fs::write(&document, &newer).unwrap();
    } else {
        let steps = aft::run_tool_call::FinishUndoSteps(&ctx);
        {
            let mut store = ctx.backup().lock();
            store.permit_temp_path_snapshots_for_test();
            assert!(store
                .snapshot(DEFAULT_SESSION_ID, &document, "word edit")
                .unwrap()
                .is_some());
        }
        aft::edit::atomic_write_source(&document, &newer).unwrap();
        drop(steps);
    }

    let restore = || {
        if checkpoint {
            handle_restore_checkpoint(
                &request(json!({
                    "id":"restore-document", "command":"restore_checkpoint", "name":"document",
                })),
                &ctx,
            )
        } else {
            handle_undo(
                &request(json!({"id":"undo-document", "command":"undo", "file":NAME})),
                &ctx,
            )
        }
    };
    let lock = root_path.join("~$notes.docx");
    let owner = lock.clone();
    aft::edit::mutation::set_before_last_look(
        &document,
        Some(Arc::new(move || fs::write(&owner, "").unwrap())),
    );
    let refused = restore();
    aft::edit::mutation::set_before_last_look(&document, None);
    assert!(!refused.success, "{refused:?}");
    assert!(
        refused
            .data
            .to_string()
            .contains("notes.docx is open in Word"),
        "{refused:?}"
    );
    assert_eq!(fs::read(&document).unwrap(), newer);
    fs::remove_file(lock).unwrap();
    let restored = restore();
    assert!(restored.success, "{restored:?}");
    assert_eq!(fs::read(document).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn document_edit_conflict_patch_keeps_external_word_save() {
    let original = super::word_with_body("January and February");
    let installed = "April and February";
    let partner = office(
        "wordprocessingml.document",
        &format!("<w:document xmlns:w='{W}'><w:body><w:p><w:r><w:t>{installed}</w:t></w:r></w:p><w:p><w:r><w:t>New terms</w:t></w:r></w:p></w:body></w:document>"),
        &[],
    );
    assert_repeated_patch_keeps_save(NAME, &original, installed, &partner);
}

#[cfg(unix)]
#[test]
fn document_edit_conflict_patch_keeps_external_text_save() {
    assert_repeated_patch_keeps_save(
        "notes.txt",
        b"January and February\n",
        "April and February",
        b"April and February\nNew terms\n",
    );
}

#[cfg(unix)]
fn assert_repeated_patch_keeps_save(name: &str, original: &[u8], installed: &str, partner: &[u8]) {
    use std::time::{Duration, Instant};

    let root = crate::helpers::thread_scratch_dir();
    let path = root.join(name);
    let side = root.join("side.ts");
    let started = root.join("formatter-started");
    let release = root.join("formatter-release");
    let stub = root.join("node_modules/.bin/oxfmt");
    fs::create_dir_all(stub.parent().unwrap()).unwrap();
    fs::write(root.join(".oxfmtrc.json"), "{}\n").unwrap();
    // The middle hunk's formatter holds the patch after its first write and
    // before it reopens the same path. No timing assumption about DOCX edits.
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'oxfmt 0.24.0'; exit 0; fi\n: > '{started}'\ni=0\nwhile [ ! -f '{release}' ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done\ncat\n",
        started = started.display(),
        release = release.display(),
    );
    crate::helpers::link_cached_executable(&stub, script.as_bytes()).unwrap();
    crate::helpers::warm_executable(&stub, &["--version"]);
    fs::write(&path, original).unwrap();
    fs::write(&side, "const n = 1;\n").unwrap();
    let ambient_path = std::env::var_os("PATH").unwrap_or_default();
    let path_env = std::env::join_paths(
        std::iter::once(stub.parent().unwrap().to_path_buf())
            .chain(std::env::split_paths(&ambient_path)),
    )
    .unwrap();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path_env.as_os_str())]);
    ok(
        &mut aft,
        json!({"id":"configure-patch", "command":"configure", "harness":"opencode", "project_root":root,
            "config":crate::test_helpers::user_config(json!({"format_on_edit":true,"formatter_timeout_secs":30}))}),
    );
    let patch = format!(
        "*** Begin Patch\n*** Update File: {name}\n@@\n-January and February\n+{installed}\n*** Update File: side.ts\n@@\n-const n = 1;\n+const n = 2;\n*** Update File: {name}\n@@\n-{installed}\n+April and May\n*** End Patch"
    );
    aft.send_silent(
        &json!({"id":"repeat-patch", "command":"apply_patch", "patch_text":patch}).to_string(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while !started.exists() {
        assert!(
            Instant::now() < deadline,
            "middle hunk's formatter did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_ne!(fs::read(&path).unwrap(), original);
    let pending = root.join("partner-save");
    fs::write(&pending, partner).unwrap();
    fs::rename(pending, &path).unwrap();
    fs::write(release, "").unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    let applied = loop {
        let frame = aft
            .try_read_next_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("patch did not reply after the formatter was released");
        if frame["id"] == "repeat-patch" {
            break frame;
        }
    };
    assert_eq!(applied["partial"], true, "{applied}");
    assert!(applied.to_string().contains(&format!(
        "{name} was changed by another program after this patch's earlier change to it, so this part wasn't applied. Read the file again."
    )), "{applied}");
    assert_eq!(fs::read(&path).unwrap(), partner);
    assert_eq!(fs::read_to_string(&side).unwrap(), "const n = 2;\n");

    let undone = ok(&mut aft, json!({"id":"undo-patch", "command":"undo"}));
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(fs::read_to_string(&side).unwrap(), "const n = 1;\n");
    let checkpoint = undone["external_change_checkpoint"]
        .as_str()
        .unwrap_or_else(|| panic!("{undone}"));
    ok(
        &mut aft,
        json!({"id":"restore-save", "command":"restore_checkpoint", "name":checkpoint}),
    );
    assert_eq!(fs::read(&path).unwrap(), partner);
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
