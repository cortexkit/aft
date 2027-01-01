use super::*;

use std::io::Cursor;

use aft_documents::{GapKind, Locator, PartKind, TextBuilder};
use image::{DynamicImage, GrayImage, ImageFormat, Luma};
use serde_json::json;

use crate::config::Config;
use crate::protocol::RawRequest;

fn png() -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::ImageLuma8(GrayImage::from_pixel(800, 600, Luma([255])))
        .write_to(&mut bytes, ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

fn context(root: &Path, cache: &Path, scans: bool) -> AppContext {
    let config = Config {
        project_root: Some(root.into()),
        storage_dir: Some(cache.into()),
        documents_scans: scans,
        ..Default::default()
    };
    crate::test_context(Box::new(crate::language::StubProvider), config)
}

fn save(ctx: &AppContext, bytes: &[u8], text: &str) {
    let cache = crate::root_cache::cache_root(&ctx.config());
    let mut base = TextBuilder::new(1_000);
    base.begin(
        PartKind::Page,
        "photo",
        None,
        1,
        Locator::Page { number: 1 },
    );
    base.gap(GapKind::PageWithoutText, Some("photo".into()), 1);
    let base = base.finish(Format::Png, None);
    let key = ContentKey::of(bytes);
    let reader = DocumentReader::global();
    reader.keep_for_test(&cache, key, base.clone());
    reader.keep_scan_for_test(&cache, key, &base, 1, text);
}

fn read(ctx: &AppContext, file: &Path) -> Response {
    let req = RawRequest {
        id: "photo".into(),
        command: "read".into(),
        session_id: None,
        lsp_hints: None,
        params: json!({"file": file}),
    };
    super::super::handle_read(&req, ctx)
}

fn grep(ctx: &AppContext, include: Option<&str>, file: Option<&Path>) -> Response {
    crate::commands::grep::handle_grep(
        &RawRequest {
            id: "photo-grep".into(),
            command: "grep".into(),
            session_id: None,
            lsp_hints: None,
            params: json!({"pattern": "alder receipt", "include": include, "path": file}),
        },
        ctx,
    )
}

#[test]
fn pictures_without_text_or_with_scans_off_reply_byte_for_byte_like_legacy_read() {
    let _guard = crate::commands::read::tests::image_decoder_test_guard();
    let root = tempfile::tempdir().unwrap();
    let blank_cache = tempfile::tempdir().unwrap();
    let text_cache = tempfile::tempdir().unwrap();
    let bytes = png();
    let file = root.path().join("screen.png");
    std::fs::write(&file, &bytes).unwrap();
    let old =
        super::super::handle_image_media("photo", bytes.clone(), super::super::ImageKind::Png);
    let expected = serde_json::to_vec(&old).unwrap();

    let blank = context(root.path(), blank_cache.path(), true);
    save(&blank, &bytes, "");
    assert_eq!(serde_json::to_vec(&read(&blank, &file)).unwrap(), expected);

    let enabled = context(root.path(), text_cache.path(), true);
    save(&enabled, &bytes, "An alder receipt for 7316 coins");
    let with_text = read(&enabled, &file);
    assert_eq!(with_text.data["attachments"], old.data["attachments"]);
    let content = with_text.data["content"].as_str().unwrap();
    assert!(
        content.contains("An alder receipt for 7316 coins"),
        "{content}"
    );
    assert_eq!(content.matches(aft_documents::SCAN_TEXT_WARNING).count(), 1);

    let disabled = context(root.path(), text_cache.path(), false);
    assert_eq!(
        serde_json::to_vec(&read(&disabled, &file)).unwrap(),
        expected
    );
}

#[test]
fn pictures_deadline_leaves_a_slow_read_in_flight_without_changing_the_reply() {
    let (_send, receive) = mpsc::channel();
    let start = Instant::now();
    let reply = Response::success("photo", json!({"byte_size": 9, "content": "An image"}));
    let expected = serde_json::to_vec(&reply).unwrap();
    let actual = Reading(Some((start + Duration::from_millis(5), receive))).finish(reply);
    assert_eq!(serde_json::to_vec(&actual).unwrap(), expected);
    assert!(
        start.elapsed() < MAX_WAIT,
        "the held receiver delayed the reply"
    );
}

#[test]
fn pictures_are_searchable_in_folders_but_require_a_name_or_glob_in_git() {
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let bytes = png();
    let file = root.join("screen.png");
    std::fs::write(&file, &bytes).unwrap();
    let ctx = context(&root, cache.path(), true);
    save(&ctx, &bytes, "An alder receipt for 7316 coins");

    let matches = grep(&ctx, None, None);
    assert_eq!(matches.data["total_matches"], 1, "{matches:?}");
    assert_eq!(matches.data["matches"][0]["place"], "photo");
    assert!(matches.data["text"].as_str().unwrap().contains("[photo]"));

    assert!(std::process::Command::new("git")
        .args(["init", "--quiet"])
        .arg(&root)
        .status()
        .unwrap()
        .success());
    let git = context(&root, cache.path(), true);
    let implicit = grep(&git, None, None);
    assert_eq!(implicit.data["total_matches"], 0, "{implicit:?}");
    for selected in [
        grep(&git, Some("*.png"), None),
        grep(&git, None, Some(&file)),
    ] {
        assert_eq!(selected.data["total_matches"], 1, "{selected:?}");
        assert_eq!(selected.data["matches"][0]["place"], "photo");
    }
    let disabled = context(&root, cache.path(), false);
    let reply = grep(&disabled, Some("*.png"), None);
    assert_eq!(reply.data["total_matches"], 0, "{reply:?}");
}
