use std::fs;
use std::path::{Path, PathBuf};

use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;
use serde_json::{json, Value};

use crate::config::Config;
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response, DEFAULT_SESSION_ID};

type Handler = fn(&RawRequest, &AppContext) -> Response;

const BINARY: &[u8] = b"const value = 1;\n// data\0\n";
const PDF: &[u8] = b"%PDF-1.7\n";

struct Fixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    ctx: AppContext,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let ctx = crate::test_context(
            crate::context::default_language_provider_factory(),
            Config {
                project_root: Some(root.clone()),
                format_on_edit: false,
                ..Config::default()
            },
        );
        {
            let mut store = ctx.backup().lock();
            store.set_storage_dir(root.join("state/backup"));
            store.permit_temp_path_snapshots_for_test();
        }
        ctx.checkpoint().lock().set_storage_dir_for_harness(
            root.join("state/checkpoints"),
            crate::harness::Harness::Opencode,
        );
        Self {
            _directory: directory,
            root,
            ctx,
        }
    }

    fn file(&self, name: &str, content: &[u8]) -> PathBuf {
        let path = self.root.join(name);
        fs::write(&path, content).unwrap();
        path
    }

    fn run(&self, handler: Handler, params: Value) -> Response {
        handler(
            &RawRequest {
                id: "text-target".into(),
                command: "test".into(),
                params,
                session_id: None,
                lsp_hints: None,
            },
            &self.ctx,
        )
    }

    fn write(&self, path: &Path) -> Response {
        self.run(
            super::write::handle_write,
            json!({"file":path,"content":"after\n"}),
        )
    }

    fn patch(&self, hunks: &str) -> Response {
        self.run(
            super::apply_patch::handle_apply_patch,
            json!({
                "patch_text": format!("*** Begin Patch\n{hunks}\n*** End Patch")
            }),
        )
    }

    fn no_backup(&self, path: &Path) {
        assert!(self
            .ctx
            .backup()
            .lock()
            .try_history(DEFAULT_SESSION_ID, path)
            .unwrap()
            .is_empty());
    }
}

fn checksum(path: &Path) -> blake3::Hash {
    blake3::hash(&fs::read(path).unwrap())
}

fn refusal(result: &Response, path: &Path, kind: &str, message: &str) {
    assert!(!result.success, "{result:?}");
    assert_eq!(result.data["code"], "not_a_text_file", "{result:?}");
    assert_eq!(result.data["path"], json!(path), "{result:?}");
    assert_eq!(result.data["kind"], kind, "{result:?}");
    assert_eq!(result.data["message"], message, "{result:?}");
}

macro_rules! refuses_format {
    ($test:ident, $name:literal, $bytes:expr, $kind:literal, $description:literal, $reason:literal) => {
        #[test]
        fn $test() {
            let f = Fixture::new();
            let path = f.file($name, $bytes);
            let before = checksum(&path);
            refusal(
                &f.write(&path),
                &path,
                $kind,
                concat!(
                    $name,
                    " ",
                    $description,
                    ", so it wasn't changed. ",
                    $reason,
                    " To replace it on purpose, delete it first."
                ),
            );
            assert_eq!(checksum(&path), before);
            f.no_backup(&path);
        }
    };
}

#[test]
fn write_refuses_documents_and_names_the_supported_operation() {
    let f = Fixture::new();
    for (name, bytes, advice) in [
        (
            "report.txt",
            PDF,
            "AFT can read this file, but not change it yet.",
        ),
        (
            "Letter.docx",
            b"PK\x03\x04\0stub",
            "Use edit or patch on the text that read shows for this document.",
        ),
        (
            "Budget.xlsx",
            b"PK\x03\x04\0stub",
            "Use edit or patch on the text that read shows for this document.",
        ),
        (
            "slides.pptx",
            b"PK\x03\x04\0stub",
            "AFT can read this file, but not change it yet.",
        ),
        (
            "book.epub",
            b"PK\x03\x04\0stub",
            "AFT can read this file, but not change it yet.",
        ),
    ] {
        let path = f.file(name, bytes);
        let response = f.write(&path);
        assert!(!response.success, "{response:?}");
        assert!(
            response.data["message"].as_str().unwrap().ends_with(advice),
            "{response:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        f.no_backup(&path);
    }
}
refuses_format!(
    picture,
    "image.txt",
    b"GIF89a",
    "picture",
    "is a picture file",
    "Text would destroy it."
);
refuses_format!(
    zip,
    "archive.bin",
    b"PK\x05\x06\0stub",
    "ZIP",
    "is a ZIP file",
    "Text would destroy it."
);
refuses_format!(
    binary,
    "data.bin",
    BINARY,
    "binary",
    "isn't a text file",
    "Text would destroy it."
);
refuses_format!(
    legacy_encoding,
    "notes.txt",
    b"caf\xe9\n",
    "Latin-1 or another legacy encoding",
    "isn't UTF-8 text (Latin-1 or another legacy encoding)",
    "AFT would destroy characters in it."
);
refuses_format!(
    windows_encoding,
    "prices.txt",
    b"12 \x80 \x96 billig\n",
    "Latin-1 or another legacy encoding",
    "isn't UTF-8 text (Latin-1 or another legacy encoding)",
    "AFT would destroy characters in it."
);
refuses_format!(
    utf16_bom,
    "notes.txt",
    b"\xff\xfeH\0i\0",
    "UTF-16",
    "isn't UTF-8 text (UTF-16)",
    "AFT would destroy characters in it."
);
refuses_format!(
    utf16_no_bom,
    "notes.txt",
    b"\0H\0i\0!",
    "UTF-16",
    "isn't UTF-8 text (UTF-16)",
    "AFT would destroy characters in it."
);

fn assert_binary_refusal(f: &Fixture, handler: Handler, params: impl FnOnce(&Path) -> Value) {
    let path = f.file("data.ts", BINARY);
    let before = checksum(&path);
    refusal(&f.run(handler, params(&path)), &path, "binary",
        "data.ts isn't a text file, so it wasn't changed. Text would destroy it. To replace it on purpose, delete it first.");
    assert_eq!(checksum(&path), before);
    f.no_backup(&path);
}

#[test]
fn edit_match() {
    assert_binary_refusal(
        &Fixture::new(),
        super::edit_match::handle_edit_match,
        |path| json!({"file":path,"match":"const value = 1;","replacement":"const value = 2;"}),
    );
}

#[test]
fn edit_append() {
    assert_binary_refusal(
        &Fixture::new(),
        super::edit_match::handle_edit_match,
        |path| json!({"file":path,"op":"append","append_content":"const more = 2;\n"}),
    );
}

#[test]
fn edit_line_range() {
    assert_binary_refusal(
        &Fixture::new(),
        super::batch::handle_batch,
        |path| json!({"file":path,"edits":[{"line_start":1,"line_end":1,"content":"const value = 2;"}]}),
    );
}

#[test]
fn edit_symbol() {
    assert_binary_refusal(
        &Fixture::new(),
        super::edit_symbol::handle_edit_symbol,
        |path| json!({"file":path,"symbol":"value","operation":"replace","content":"const value = 2;"}),
    );
}

#[test]
fn edit_hashline_with_a_tag_from_before_the_file_became_binary() {
    let f = Fixture::new();
    let registration = f.ctx.hashline_bindings().register(
        &f.root,
        DEFAULT_SESSION_ID,
        crate::hashline::integration::RegistrationRequest {
            configured_enabled: true,
            edit_slot_survives: true,
            read_slot_survives: true,
        },
    );
    assert!(registration.effective);
    let path = f.file("data.ts", b"const value = 1;\n");
    let tagged = f.run(
        super::read::handle_read,
        json!({"file":path,"_hashline_requested_path":"data.ts"}),
    );
    let tag = tagged.data["hashline_tag"]
        .as_str()
        .expect("file got a tag");
    fs::write(&path, BINARY).unwrap();
    let before = checksum(&path);
    let result = f.run(
        super::hashline::handle_edit,
        json!({"patch":format!("[data.ts#{tag}]\nPUT 1:\n+const value = 2;")}),
    );
    refusal(&result, &path, "binary",
        "data.ts isn't a text file, so it wasn't changed. Text would destroy it. To replace it on purpose, delete it first.");
    assert_eq!(checksum(&path), before);
    f.no_backup(&path);
}

#[test]
fn ast_replace() {
    assert_binary_refusal(
        &Fixture::new(),
        super::ast_replace::handle_ast_replace,
        |path| json!({"lang":"typescript","paths":[path],"pattern":"const value = 1;","rewrite":"const value = 2;","dry_run":false}),
    );
}

#[test]
fn extract_function() {
    assert_binary_refusal(
        &Fixture::new(),
        super::extract_function::handle_extract_function,
        |path| json!({"file":path,"name":"extracted","start_line":1,"end_line":2}),
    );
}

#[test]
fn inline_symbol() {
    assert_binary_refusal(
        &Fixture::new(),
        super::inline_symbol::handle_inline_symbol,
        |path| json!({"file":path,"symbol":"value","call_site_line":2}),
    );
}

#[test]
fn move_symbol_refuses_before_changing_the_source() {
    let f = Fixture::new();
    let source = f.file("from.ts", b"export function moved() { return 1; }\n");
    let destination = f.file("dest.ts", PDF);
    let from_before = checksum(&source);
    let dest_before = checksum(&destination);
    let response = f.run(
        super::move_symbol::handle_move_symbol,
        json!({
            "file":source,"symbol":"moved","destination":destination
        }),
    );
    refusal(&response, &destination, "PDF",
        "dest.ts is a PDF file, so it wasn't changed. Text would destroy it. To replace it on purpose, delete it first.");
    assert_eq!(checksum(&destination), dest_before);
    assert_eq!(checksum(&source), from_before);
    f.no_backup(&destination);
    f.no_backup(&source);
}

#[test]
fn patch_add_existing_binary() {
    let f = Fixture::new();
    let path = f.file("budget.xlsx", b"PK\x03\x04\0stub");
    let before = checksum(&path);
    let response = f.patch(&format!("*** Add File: {}\n+replacement", path.display()));
    assert!(!response.success, "{response:?}");
    assert_eq!(
        response.data["failures"][0]["error"],
        "Use edit or patch on the text that read shows for this document."
    );
    assert_eq!(checksum(&path), before);
    f.no_backup(&path);
}

#[test]
fn patch_update_binary_does_not_stop_later_text_update() {
    let f = Fixture::new();
    let path = f.file("data.txt", PDF);
    let text = f.file("other.txt", b"old\n");
    let before = checksum(&path);
    let text_before = checksum(&text);
    let response = f.patch(&format!(
        "*** Update File: {}\n@@\n-%PDF-1.7\n+overwrite\n*** Update File: {}\n@@\n-old\n+new",
        path.display(),
        text.display()
    ));
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["partial"], true);
    assert_eq!(
        response.data["failures"][0],
        json!({
            "path": path,"code":"invalid_request",
            "error":"AFT can read this file, but not change it yet."
        })
    );
    assert_eq!(checksum(&path), before);
    f.no_backup(&path);
    assert_ne!(checksum(&text), text_before);
    assert_eq!(fs::read(&text).unwrap(), b"new\n");
}

#[test]
fn empty_spreadsheet_placeholder_can_be_written() {
    let f = Fixture::new();
    let path = f.file("empty.xlsx", b"");
    let before = checksum(&path);
    let response = f.write(&path);
    assert!(response.success, "{response:?}");
    assert_ne!(checksum(&path), before);
    assert_eq!(fs::read(path).unwrap(), b"after\n");
}

#[test]
fn undo_restores_deleted_binary() {
    let f = Fixture::new();
    let path = f.file("data.bin", BINARY);
    let before = checksum(&path);
    let deleted = f.run(super::delete_file::handle_delete_file, json!({"file":path}));
    assert!(deleted.success, "{deleted:?}");
    assert!(!path.exists());
    f.ctx.backup().lock().finish_undo_steps();
    let undone = f.run(super::undo::handle_undo, json!({"file":path}));
    assert!(undone.success, "{undone:?}");
    assert_eq!(checksum(&path), before);
}

#[test]
fn checkpoint_restore_overwrites_current_binary_with_saved_binary() {
    let f = Fixture::new();
    let path = f.file("data.bin", BINARY);
    let before = checksum(&path);
    let checkpoint = f.run(
        super::checkpoint::handle_checkpoint,
        json!({"name":"baseline","files":[path]}),
    );
    assert!(checkpoint.success, "{checkpoint:?}");
    fs::write(&path, PDF).unwrap();
    assert_ne!(checksum(&path), before);
    let restored = f.run(
        super::restore_checkpoint::handle_restore_checkpoint,
        json!({"name":"baseline"}),
    );
    assert!(restored.success, "{restored:?}");
    assert_eq!(checksum(&path), before);
}
