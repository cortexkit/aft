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

fn read_request(file: &Path, sees_picture: bool) -> RawRequest {
    RawRequest {
        id: "photo".into(),
        command: "read".into(),
        session_id: None,
        lsp_hints: None,
        params: json!({"file": file, "vision_capability": sees_picture}),
    }
}

fn read(ctx: &AppContext, file: &Path, sees_picture: bool) -> Response {
    super::super::handle_read(&read_request(file, sees_picture), ctx)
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
    assert_eq!(
        serde_json::to_vec(&read(&blank, &file, false)).unwrap(),
        expected
    );

    let enabled = context(root.path(), text_cache.path(), true);
    save(&enabled, &bytes, "An alder receipt for 7316 coins");
    let with_text = read(&enabled, &file, false);
    assert_eq!(with_text.data["attachments"], old.data["attachments"]);
    let content = with_text.data["content"].as_str().unwrap();
    assert!(
        content.contains("An alder receipt for 7316 coins"),
        "{content}"
    );
    assert_eq!(content.matches(aft_documents::SCAN_TEXT_WARNING).count(), 1);
    assert_eq!(
        serde_json::to_vec(&read(&enabled, &file, true)).unwrap(),
        expected
    );

    let disabled = context(root.path(), text_cache.path(), false);
    assert_eq!(
        serde_json::to_vec(&read(&disabled, &file, false)).unwrap(),
        expected
    );
}

#[test]
fn pictures_omitted_for_a_text_only_model_still_return_saved_scan_text() {
    let _guard = crate::commands::read::tests::image_decoder_test_guard();
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let bytes = png();
    let file = root.path().join("screen.png");
    std::fs::write(&file, &bytes).unwrap();
    let ctx = context(root.path(), cache.path(), true);
    save(&ctx, &bytes, "An alder receipt for 7316 coins");
    let _types = crate::call_image_types::enter(crate::call_image_types::ImageTypes::from_call(
        &json!({"image_types": []}),
    ));
    let response = read(&ctx, &file, true);
    assert!(response.success);
    assert_eq!(response.data["attachments"], json!([]));
    assert_eq!(response.data["byte_size"], bytes.len());
    let content = response.data["content"].as_str().unwrap();
    assert!(content.contains("This model can't see pictures."));
    assert!(content.contains("An alder receipt for 7316 coins"));
    assert!(!content.contains("scaled"));
}

#[test]
fn pictures_deadline_leaves_a_slow_read_in_flight_without_changing_the_reply() {
    let (_send, receive) = mpsc::channel();
    let start = Instant::now();
    let reply = Response::success("photo", json!({"byte_size": 9, "content": "An image"}));
    let expected = serde_json::to_vec(&reply).unwrap();
    let actual = Reading(Some((start + Duration::from_millis(5), receive)))
        .finish(&read_request(Path::new("screen.png"), false), reply);
    assert_eq!(serde_json::to_vec(&actual).unwrap(), expected);
    assert!(
        start.elapsed() < MAX_WAIT,
        "the held receiver delayed the reply"
    );
}

#[test]
fn pictures_at_full_size_do_not_wait_for_saved_text() {
    let (_send, receive) = mpsc::channel();
    let start = Instant::now();
    let reply = Response::success(
        "photo",
        json!({"content":"An image", "attachments":[{"resized":false,"data":"AA=="}]}),
    );
    let expected = serde_json::to_vec(&reply).unwrap();
    let actual = Reading(Some((start + Duration::from_secs(3), receive)))
        .finish(&read_request(Path::new("screen.png"), true), reply);
    assert_eq!(serde_json::to_vec(&actual).unwrap(), expected);
    assert!(start.elapsed() < MAX_WAIT);
}

#[test]
fn pictures_scaled_for_vision_get_scan_text_bounded_at_a_line() {
    let mut base = TextBuilder::new(8_000);
    base.begin(
        PartKind::Page,
        "photo",
        None,
        1,
        Locator::Page { number: 1 },
    );
    let line = "abü".repeat(200);
    for _ in 0..8 {
        base.line(&line);
    }
    let mut doc = base.finish(Format::Png, None);
    doc.parts[0].source = Some(PartSource::Scan);
    let doc = Arc::new(doc);
    let (send, receive) = mpsc::channel();
    send.send(doc).unwrap();
    let reply = Response::success(
        "photo",
        json!({"content":"An image", "attachments":[{"resized":true,"data":"AA=="}]}),
    );
    let actual = Reading(Some((Instant::now() + MAX_WAIT, receive)))
        .finish(&read_request(Path::new("screen.png"), true), reply);
    let text = actual.data["content"].as_str().unwrap();
    let (_, clipped) = text.split_once(aft_documents::SCAN_TEXT_WARNING).unwrap();
    assert!(clipped.trim().len() <= MAX_TEXT);
    let lines: Vec<_> = clipped.trim().lines().collect();
    assert_eq!(
        lines,
        ["── photo ──", &line, &line, &line, &line, &line, MORE_TEXT]
    );
}

#[test]
fn pictures_are_searchable_in_folders_but_require_a_name_or_glob_in_git() {
    let _guard = crate::commands::read::tests::image_decoder_test_guard();
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let mut bytes = png();
    bytes.resize(31 * 1024, 0);
    let file = root.join("screen.png");
    std::fs::write(&file, &bytes).unwrap();
    let ctx = context(&root, cache.path(), true);
    save(&ctx, &bytes, "An alder receipt for 7316 coins");
    assert!(read(&ctx, &file, false).data["content"]
        .as_str()
        .unwrap()
        .contains("An alder receipt"));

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

#[test]
fn pictures_broad_grep_does_not_open_unknown_pictures_or_displace_documents() {
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let ctx = context(&root, cache.path(), true);
    let cache = crate::root_cache::cache_root(&ctx.config());
    let eml = b"Subject: Invoice\n\nAn alder receipt for 7316 coins.\n";
    let doc = aft_documents::read(Format::Email, eml, &aft_documents::Limits::default()).unwrap();
    DocumentReader::global().keep_for_test(&cache, ContentKey::of(eml), doc);
    for i in 0..3 {
        std::fs::write(root.join(format!("mail-{i}.eml")), eml).unwrap();
    }
    let mut photo = png();
    photo.resize(31 * 1024, 0);
    for i in 0..300 {
        std::fs::write(root.join(format!("screen-{i}.png")), &photo).unwrap();
    }
    std::fs::write(root.join("tiny.png"), png()).unwrap();
    std::fs::create_dir(root.join("Family.photoslibrary")).unwrap();
    std::fs::write(root.join("Family.photoslibrary/large.png"), photo).unwrap();

    let opens = crate::project_content::Probe::new(&root);
    let result = grep(&ctx, None, None);
    assert_eq!(result.data["total_matches"], 3, "{result:?}");
    assert_eq!(result.data["pictures_without_text"], 300, "{result:?}");
    assert!(result.data.get("documents_pending").is_none());
    assert_eq!(result.data["complete"], false);
    let paths = opens.paths();
    assert_eq!(paths.len(), 3, "{paths:?}");
    assert!(
        paths
            .iter()
            .all(|path| path.extension().is_some_and(|ext| ext == "eml")),
        "{paths:?}"
    );
    let text = result.data["text"].as_str().unwrap();
    assert!(
        text.contains("The text in 300 pictures isn't known yet, so matches there aren't listed."),
        "{text}"
    );
    assert!(!text.contains("still being read"), "{text}");
    drop(opens);

    let opens = crate::project_content::Probe::new(&root);
    let found = crate::commands::semantic_search::handle_semantic_search(
        &RawRequest {
            id: "photo-search".into(),
            command: "search".into(),
            session_id: None,
            lsp_hints: None,
            params: json!({"pattern": "alder receipt"}),
        },
        &ctx,
    );
    assert!(found.success, "{found:?}");
    assert_eq!(found.data["pictures_without_text"], 300, "{found:?}");
    let paths = opens.paths();
    let pictures: Vec<_> = paths
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "png"))
        .collect();
    assert!(
        pictures.is_empty(),
        "search opened {} pictures; first: {:?}",
        pictures.len(),
        pictures.first()
    );
}
