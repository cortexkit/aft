use std::cell::{Cell, RefCell};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use aft::context::AppContext;
use aft::protocol::{RawRequest, Response};
use aft_tools::commands::document_author::with_lookup;
use serde_json::{json, Value};

use super::{office, W};

fn context(root: &Path) -> AppContext {
    aft_documents::DocumentReader::set_executable_for_test(
        crate::test_helpers::aft_binary::source_binary(),
    );
    aft_tools::tools_test_support::test_context(
        Box::new(aft::parser::TreeSitterProvider::new()),
        aft::config::Config {
            project_root: Some(fs::canonicalize(root).unwrap()),
            storage_dir: Some(root.join("store")),
            format_on_edit: false,
            ..Default::default()
        },
    )
}

fn document(path: &Path, tracked: bool, body: &str) {
    let main = format!(r#"<w:document xmlns:w="{W}"><w:body>{body}</w:body></w:document>"#);
    let settings =
        format!(r#"<w:settings xmlns:w="{W}"><w:trackRevisions w:val="{tracked}"/></w:settings>"#);
    fs::write(
        path,
        office(
            "wordprocessingml.document",
            &main,
            &[("word/settings.xml", &settings)],
        ),
    )
    .unwrap();
}

const BODY: &str =
    "<w:p><w:r><w:t>old text</w:t></w:r></w:p><w:p><w:r><w:t>second line</w:t></w:r></w:p>";

fn request(command: &str, params: Value) -> RawRequest {
    RawRequest {
        id: format!("author-{command}"),
        command: command.into(),
        lsp_hints: None,
        session_id: Some("word-author".into()),
        params,
    }
}

fn edit(ctx: &AppContext, path: &Path, old: &str, new: &str, preview: bool) -> Response {
    aft_tools::commands::edit_match::handle_edit_match(
        &request(
            "edit_match",
            json!({"file":path,"match":old,"replacement":new,"preview":preview}),
        ),
        ctx,
    )
}

fn assert_ok(response: Response) {
    assert!(response.success, "{}", response.data);
}

fn xml(path: &Path) -> String {
    let mut archive = zip::ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
    let mut text = String::new();
    archive
        .by_name("content/main.xml")
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    text
}

fn assert_revision_author(path: &Path, escaped_name: &str, minimum: usize) {
    let xml = xml(path);
    let authors = xml.matches(":author=").count();
    assert!(authors >= minimum, "{xml}");
    assert!(xml.contains(":ins ") && xml.contains(":del "), "{xml}");
    assert_eq!(
        xml.matches(&format!(":author=\"{escaped_name}\"")).count(),
        authors,
        "{xml}"
    );
}

#[test]
fn document_author_tracks_changes_with_foreign_names_and_reflects_renames() {
    let root = tempfile::tempdir().unwrap();
    let ctx = context(root.path());
    let file = root.path().join("notes.docx");
    let names = Rc::new(RefCell::new(["Nova", "Ada & Éva \"李\""].to_vec()));
    let replies = Rc::clone(&names);
    with_lookup(
        Some(move |_| Some(replies.borrow_mut().pop().unwrap().to_owned())),
        || {
            for expected in ["Ada &amp; Éva &quot;李&quot;", "Nova"] {
                document(&file, true, BODY);
                assert_ok(edit(&ctx, &file, "old text", "changed text", false));
                assert_revision_author(&file, expected, 2);
            }
        },
    );
    assert!(names.borrow().is_empty());
}

#[test]
fn document_author_falls_back_without_a_fonso_or_an_answer() {
    let root = tempfile::tempdir().unwrap();
    let ctx = context(root.path());
    let word = root.path().join("notes.docx");
    for (index, lookup) in [None, Some(false), Some(true)].into_iter().enumerate() {
        document(&word, true, BODY);
        let calls = Rc::new(Cell::new(0));
        let seen = Rc::clone(&calls);
        let start = Instant::now();
        let lookup = lookup.map(|silent| {
            move |deadline: Instant| {
                seen.set(seen.get() + 1);
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(remaining <= Duration::from_secs(1));
                if silent {
                    std::thread::sleep(remaining);
                }
                None
            }
        });
        with_lookup(lookup, || {
            assert_ok(edit(&ctx, &word, "old text", "changed text", false))
        });
        if index == 2 {
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "an unanswered name lookup delayed the edit"
            );
        }
        assert_eq!(calls.get(), usize::from(index > 0));
        assert_revision_author(&word, "CortexKit", 2);
    }
}

#[test]
fn document_author_asks_only_once_for_multiple_hunks_in_one_file() {
    let root = tempfile::tempdir().unwrap();
    let ctx = context(root.path());
    let word = root.path().join("notes.docx");
    document(&word, true, BODY);
    let calls = Rc::new(Cell::new(0));
    let seen = Rc::clone(&calls);
    with_lookup(
        Some(move |_| {
            seen.set(seen.get() + 1);
            Some("Ada".into())
        }),
        || {
            let patch = "*** Begin Patch\n*** Update File: notes.docx\n@@\n-old text\n+new text\n*** Update File: notes.docx\n@@\n-second line\n+final line\n*** End Patch";
            assert_ok(aft_tools::commands::apply_patch::handle_apply_patch(
                &request("apply_patch", json!({"patch_text": patch})),
                &ctx,
            ));
        },
    );
    assert_eq!(calls.get(), 1);
    assert_revision_author(&word, "Ada", 4);
}

#[test]
fn document_author_uses_the_workers_sponsor_in_word() {
    let root = tempfile::tempdir().unwrap();
    let ctx = context(root.path());
    let word = root.path().join("notes.docx");
    document(&word, true, BODY);
    let worker = serde_json::from_value(json!({
        "owner":{"kind":"reserved","module_id":"prefrontal"},
        "ref":"word-worker","scope_epoch":1,"kind":"worker","owner_authorized":true,
        "attributes":{"agent_id":"worker","on_behalf_of_agent":"sponsoring-agent"},
    }))
    .unwrap();
    aft_subc::subc::with_document_author_for_test(
        &worker,
        |id, _| {
            assert_eq!(id, "sponsoring-agent");
            Some("Ada".into())
        },
        || assert_ok(edit(&ctx, &word, "old text", "changed text", false)),
    );
    assert_revision_author(&word, "Ada", 2);
}

#[test]
fn document_author_does_not_ask_for_plain_untracked_preview_or_refused_edits() {
    let root = tempfile::tempdir().unwrap();
    let ctx = context(root.path());
    let plain = root.path().join("notes.txt");
    let word = root.path().join("notes.docx");
    fs::write(&plain, "old text\n").unwrap();
    with_lookup(
        Some(|_| panic!("this edit must not ask about attribution")),
        || {
            assert_ok(edit(&ctx, &plain, "old text", "new text", false));
            document(&word, false, BODY);
            assert_ok(edit(&ctx, &word, "old text", "new text", false));
            assert!(!xml(&word).contains(":author="));
            document(&word, true, BODY);
            let before = fs::read(&word).unwrap();
            assert_ok(edit(&ctx, &word, "old text", "new text", true));
            assert_eq!(fs::read(&word).unwrap(), before);
            document(&word, true, "<w:p><w:fldSimple w:instr='PAGE'><w:r><w:t>computed</w:t></w:r></w:fldSimple></w:p>");
            assert!(!edit(&ctx, &word, "computed", "changed", false).success);
        },
    );
}
