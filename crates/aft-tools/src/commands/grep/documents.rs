use std::io;
use std::path::Path;
use std::time::Instant;

use aft_base::native_stat::NativeStat;
use aft_documents::Format;
use aft_index::document_list::source::{self, Outcome, ReadOutcome};
use aft_index::document_list::DocumentIdentity;

#[cfg(test)]
mod discovery_tests;
#[cfg(all(test, unix))]
mod page_tests;
use aft_index::grep_executor::documents::{
    CheckedStat, DocumentReport, PictureRead, PictureSelection,
};
use serde_json::{json, Value};

use crate::commands::document::{self, Input, Mode, Opened};

pub(super) fn enabled() -> bool {
    // Benchmark the same grep request with and without the document lane.
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("AFT_TEST_GREP_TEXT_ONLY").is_some() {
        return false;
    }
    true
}

pub(super) fn include_formats(include: &[String]) -> Vec<Format> {
    let mut formats = Vec::new();
    for glob in include.iter().flat_map(|glob| super::expand_braces(glob)) {
        if let Some(format) = Format::from_name(Path::new(&glob)) {
            if !formats.contains(&format) {
                formats.push(format);
            }
        }
    }
    formats
}

pub(super) fn picture_glob(glob: &str) -> bool {
    Format::candidate(Path::new(glob), true).is_some_and(Format::is_picture)
}

pub(super) fn picture_selection(
    req: &crate::protocol::RawRequest,
    scope: &crate::grep_executor::GrepScope,
    include: &[String],
) -> PictureSelection {
    let expanded: Vec<_> = include
        .iter()
        .flat_map(|glob| super::expand_braces(glob))
        .collect();
    let photo_globs: Vec<_> = expanded
        .iter()
        .filter(|glob| picture_glob(glob))
        .cloned()
        .collect();
    let only_includes = !photo_globs.is_empty() && expanded.len() == photo_globs.len();
    let (paths, only_paths) = super::path_patterns::pictures(&req.params, scope);
    PictureSelection {
        includes: super::build_path_filters(&photo_globs, &[]).unwrap_or_default(),
        paths,
        only: only_includes || only_paths,
    }
}

fn check_read_path(path: &Path) -> io::Result<()> {
    if aft_db::read_fence::refuses(path) || aft_base::read_deny::leaves_out_target(path) {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    Ok(())
}

fn checked_file(path: &Path) -> io::Result<(std::fs::File, std::fs::Metadata)> {
    checked_file_with_observation(path).map(|(file, metadata, _)| (file, metadata))
}

fn checked_file_with_observation(
    path: &Path,
) -> io::Result<(std::fs::File, std::fs::Metadata, bool)> {
    check_read_path(path)?;
    aft_base::cloud_files::require_local(path)?;
    let (file, metadata, regular_leaf) =
        aft_base::project_content::open_with_path_observation(path)?;
    aft_base::cloud_files::require_local_metadata(path, &metadata)?;
    Ok((file, metadata, regular_leaf))
}

fn checked(path: &Path) -> io::Result<Opened> {
    let (file, metadata) = checked_file(path)?;
    Ok(Opened::from_file(path, file, metadata))
}

fn optional<T>(result: Option<io::Result<T>>) -> io::Result<T> {
    result.unwrap_or_else(|| Err(io::Error::from(io::ErrorKind::TimedOut)))
}

pub(in crate::commands) fn stamp(
    path: &Path,
    deadline: Instant,
) -> io::Result<Option<CheckedStat>> {
    optional(crate::bounded_io::with_optional_read(|| {
        crate::bounded_io::run(path, Some(deadline), |path| {
            let (file, metadata, regular_leaf) = checked_file_with_observation(&path)?;
            Ok(NativeStat::from_open_file_metadata(&file, &metadata, &path)
                .ok()
                .map(|stamp| CheckedStat {
                    stamp,
                    regular_leaf,
                }))
        })
    }))
}

pub(in crate::commands) fn stamp_path(
    path: &Path,
    deadline: Instant,
) -> io::Result<Option<NativeStat>> {
    optional(crate::bounded_io::with_optional_read(|| {
        crate::bounded_io::observe_path(path, deadline, |path| {
            check_read_path(path)?;
            aft_base::project_content::stamp_for_document_rejection(path)
        })
    }))
}

pub(in crate::commands) fn read(
    path: &Path,
    cache: &Path,
    deadline: Instant,
    scans: bool,
    picture: Option<PictureRead<'_>>,
) -> io::Result<ReadOutcome> {
    read_with_batch(path, cache, deadline, scans, None, picture)
}

pub(in crate::commands) fn read_with_batch(
    path: &Path,
    cache: &Path,
    deadline: Instant,
    scans: bool,
    batch: Option<&source::SearchBatch>,
    picture: Option<PictureRead<'_>>,
) -> io::Result<ReadOutcome> {
    let format = Format::candidate(path, scans);
    let photo = format.is_some_and(Format::is_picture);
    if photo && picture.is_none() {
        return Ok(ReadOutcome {
            answer: Outcome::Pending,
            remembered: None,
        });
    }
    if photo || format.is_some_and(Format::is_mail) {
        // A timeout opening or loading one file leaves it pending. Neither
        // step should replace the matches already found with an I/O error.
        let (stamp, prepared, _bytes) = optional(crate::bounded_io::with_optional_read(|| {
            let open = crate::bounded_io::run(path, Some(deadline), |path| {
                let (file, _) = checked_file(&path)?;
                source::OpenDocument::from_open_file(file, &path)
            })?;
            let bytes = batch
                .map(|batch| batch.reserve(&open, deadline))
                .transpose()?;
            let stamp = open.stamp.clone();
            #[cfg(test)]
            tests::pause_mail_reader(path, deadline);
            let prepared = if batch.is_some() || photo {
                open.prepare(path, cache, deadline)?
            } else {
                open.prepare_for_search(path, deadline)?
            };
            Ok((stamp, prepared, bytes))
        }))?;
        let (answer, identity) = match picture {
            Some(PictureRead {
                model_storage,
                remaining,
            }) if photo => prepared.search_picture(cache, deadline, model_storage, remaining),
            _ => prepared.search(cache, deadline, scans, batch),
        };
        return Ok(ReadOutcome {
            answer,
            remembered: stamp.zip(identity),
        });
    }
    let (input, stamp): (Option<Input>, Option<NativeStat>) =
        optional(crate::bounded_io::with_optional_read(|| {
            crate::bounded_io::run(path, Some(deadline), move |path| {
                let opened = checked(&path)?;
                let before = matches!(format, Some(Format::Word | Format::Pdf))
                    .then(|| {
                        NativeStat::from_open_file_metadata(opened.file(), opened.metadata(), &path)
                            .ok()
                    })
                    .flatten();
                let input = opened.prepare()?;
                // The read still supplies its answer if the file changed. Only
                // stable bytes can supply a stamp for a future search or scan.
                let stable = before.filter(|stamp| {
                    NativeStat::read_open_file(opened.file(), &path)
                        .as_ref()
                        .ok()
                        == Some(stamp)
                });
                Ok((input, stable))
            })
        }))?;
    let mut remembered = None;
    Ok(ReadOutcome {
        answer: match input.map(|input| {
            input.resolve_observing_native(cache, Mode::Read(deadline), scans, |content, text| {
                remembered =
                    stamp.map(|stamp| (stamp, DocumentIdentity::from_native_text(content, text)));
            })
        }) {
            None => Outcome::NotDocument,
            Some(document::Outcome::Text(text)) => Outcome::Text(text),
            Some(document::Outcome::Pending) => Outcome::Pending,
            Some(document::Outcome::Error(reason)) => Outcome::Failed(reason),
        },
        remembered,
    })
}

pub(in crate::commands) fn disclose(body: &mut Value, documents: &DocumentReport, project: &Path) {
    if aft_documents::SCANS_SUPPORTED && shows_scan_place(body) {
        append(body, aft_documents::SCAN_TEXT_WARNING);
    }
    if documents.pending > 0 {
        body["documents_pending"] = json!(documents.pending);
        let subject = if documents.pending == 1 {
            "document is"
        } else {
            "documents are"
        };
        append(
            body,
            &format!(
                "{} {subject} still being read; ask again in a moment.",
                documents.pending
            ),
        );
    }
    if documents.unknown_pictures() > 0 {
        body["pictures_without_text"] = json!(documents.unknown_pictures());
        if documents.pictures_without_text > 0 {
            let count = documents.pictures_without_text;
            let (pictures, matches) = if count == 1 {
                ("picture", "a match there isn't listed")
            } else {
                ("pictures", "matches there aren't listed")
            };
            let heic = if cfg!(target_os = "macos") {
                ",heic,heif"
            } else {
                ""
            };
            append(body, &format!("The text in {count} {pictures} isn't known yet, so {matches}. Search with include \"*.{{jpg,jpeg,png,webp,tif,tiff{heic}}}\" to read them, newest first."));
        }
        if documents.pictures_to_continue > 0 {
            let count = documents.pictures_to_continue;
            let pictures = if count == 1 { "picture" } else { "pictures" };
            append(body, &format!("The text in {count} more {pictures} isn't known yet. Repeat the search to go on."));
        }
    }
    if documents.excess > 0 {
        body["documents_over_limit"] = json!(documents.excess);
        append(body, &format!("{} documents over the {}-document limit weren't searched. Narrow with `path` or `include`.",
            documents.excess, aft_index::document_list::document_limit()));
    }
    // A walk that stopped at its file limit has said so already, for every file.
    if documents.incomplete_walk && body["walk_truncated"] != true {
        body["document_walk_incomplete"] = json!(true);
        append(
            body,
            "Document discovery stopped early; some documents may not have been searched.",
        );
    }
    if let Some(first) = documents.partly_searched.first() {
        let count = documents.partly_searched.len();
        body["documents_partly_searched"] = json!(count);
        let file = super::display_path(first, project);
        let note = if count == 1 {
            format!(
                "{file} has parts without readable text, so a match there isn't listed. \
                 `read` on it says which."
            )
        } else {
            format!(
                "{count} documents have parts without readable text, so matches there aren't \
                 listed, for example {file}. `read` on a document says which."
            )
        };
        append(body, &note);
    }
    if documents.pending > 0
        || documents.unknown_pictures() > 0
        || documents.excess > 0
        || !documents.partly_searched.is_empty()
        || documents.incomplete_walk
        || !documents.failed.is_empty()
    {
        body["complete"] = json!(false);
    }
    if !documents.failed.is_empty() {
        const DOCUMENT_FAILURES_SHOWN: usize = 5;
        body["documents_unreadable"] = json!(documents.failed.len());
        let mut note = String::from("Couldn't search these documents:");
        let errors = documents
            .failed
            .iter()
            .take(DOCUMENT_FAILURES_SHOWN)
            .map(|(path, reason)| {
                let file = super::display_path(path, project);
                note.push_str(&format!("\n{file}: {reason}"));
                json!({"file": file, "reason": reason})
            })
            .collect::<Vec<_>>();
        body["document_errors"] = json!(errors);
        let more = documents
            .failed
            .len()
            .saturating_sub(DOCUMENT_FAILURES_SHOWN);
        if more > 0 {
            let envelope = aft_index::list_surfaces::grep::document_errors_envelope(
                errors.len(),
                documents.failed.len(),
            );
            body["document_errors_list_envelope"] = json!(envelope);
            note.push_str(&format!("\nand {more} more"));
        }
        append(body, &note);
    }
}

fn shows_scan_place(value: &Value) -> bool {
    let scan_place = value
        .get("place")
        .and_then(Value::as_str)
        .is_some_and(|place| {
            if place == "photo" {
                return value
                    .get("file")
                    .and_then(Value::as_str)
                    .is_some_and(picture_glob);
            }
            let Some(page) = place
                .strip_prefix("page ")
                .and_then(|page| page.strip_suffix(", scan"))
            else {
                return false;
            };
            // A numbered PDF page can also have a printed label in parentheses.
            let number = page.split_once(" (").map_or(page, |(number, _)| number);
            number.parse::<u32>().is_ok_and(|number| number > 0)
        });
    scan_place
        || match value {
            Value::Array(values) => values.iter().any(shows_scan_place),
            Value::Object(fields) => fields.values().any(shows_scan_place),
            _ => false,
        }
}

pub(in crate::commands) fn append(body: &mut Value, note: &str) {
    let text = body["text"].as_str().unwrap_or_default();
    body["text"] = json!(format!("{text}\n\n{note}"));
}

pub(super) fn row(row: &crate::search_index::GrepMatch, text: &str, file: &str) -> String {
    match &row.place {
        Some(place) => format!("{file}:{}: {text} [{place}]", row.line),
        None => format!("{}: {text}", row.line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        static SLOW_MAIL: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn pause_mail_reader(path: &Path, deadline: Instant) {
        if SLOW_MAIL
            .get()
            .is_some_and(|name| path.file_name().is_some_and(|file| file == name))
        {
            SLOW_MAIL.set(None);
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn document_grep_saves_a_mixed_pdfs_native_text_for_background_scans() {
        use aft_documents::{DocumentReader, GapKind, Locator, PartKind, TextBuilder};
        use aft_index::document_list::DocumentList;
        use aft_store::ContentKey;
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        // The saved list header uses the canonical path spelling,
        // including the verbatim path prefix on Windows.
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("mixed.pdf");
        let bytes = b"%PDF-1.4\nfixture for cached native and scanned text";
        std::fs::write(&path, bytes).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        let store = tempfile::tempdir().unwrap();
        let ctx = crate::test_context(
            crate::context::default_language_provider_factory(),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(store.path().to_path_buf()),
                documents_scans: true,
                ..Default::default()
            },
        );
        let cache = crate::root_cache::cache_root(&ctx.config());
        let mut builder = TextBuilder::new(1_000);
        builder.begin(
            PartKind::Page,
            "page 1",
            None,
            1,
            Locator::Page { number: 1 },
        );
        builder.line("native needle");
        builder.begin(
            PartKind::Page,
            "page 2",
            None,
            1,
            Locator::Page { number: 2 },
        );
        builder.gap(GapKind::PageWithoutText, Some("page 2".into()), 1);
        let native = builder.finish(Format::Pdf, None);
        let key = ContentKey::of(bytes);
        let reader = DocumentReader::global();
        reader.keep_for_test(&cache, key, native.clone());
        let grep = |pattern: &str| {
            let req = serde_json::from_value(
                json!({"id":"mixed-pdf", "command":"grep", "pattern":pattern}),
            )
            .unwrap();
            super::super::handle_grep(&req, &ctx)
        };
        let reply = grep("native needle");
        assert!(reply.success, "{:?}", reply.data);
        assert_eq!(reply.data["total_matches"], 1, "{:?}", reply.data);

        let list = DocumentList::load(&cache, &root);
        let stamp = NativeStat::read(&path).unwrap();
        let saved = list
            .known(Path::new("mixed.pdf"), &stamp)
            .unwrap_or_else(|| {
                panic!("grep did not save a usable entry at {root:?} for {stamp:?}")
            });
        assert_eq!(
            json!(saved),
            json!(DocumentIdentity::from_native_text(key, &native))
        );
        let Some(Outcome::Text(text_for_fill)) = source::known(&cache, saved, true) else {
            panic!("the saved entry did not retain the native PDF text");
        };
        assert_eq!(
            text_for_fill
                .scan_candidates()
                .map(|page| page.number)
                .collect::<Vec<_>>(),
            [2]
        );

        // A saved scan can answer the next search without replacing the
        // native proof the fill needs if that scan is evicted later.
        reader.keep_scan_for_test(&cache, key, &native, 2, "scanned needle");
        let reply = grep("scanned needle");
        assert_eq!(reply.data["total_matches"], 1, "{:?}", reply.data);
        let read = read_with_batch(
            &path,
            &cache,
            Instant::now() + Duration::from_secs(5),
            true,
            None,
            None,
        )
        .unwrap();
        assert!(matches!(read.answer, Outcome::Text(text) if text.text.contains("scanned needle")));
        assert_eq!(json!(read.remembered.unwrap().1), json!(saved));
    }

    #[test]
    fn document_grep_keeps_partial_matches_when_mail_reader_reaches_deadline() {
        use aft_documents::{read, DocumentReader, Limits};
        use aft_store::ContentKey;
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(dir.path());
        let storage = tempfile::tempdir().unwrap();
        let ctx = crate::test_context(
            crate::context::default_language_provider_factory(),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(storage.path().to_path_buf()),
                ..Default::default()
            },
        );
        let cache = crate::root_cache::cache_root(&ctx.config());
        for (name, bytes, seconds) in [
            ("fast.eml", b"Subject: Fast\n\nfast needle\n".as_slice(), 20),
            ("slow.eml", b"Subject: Slow\n\nslow needle\n".as_slice(), 10),
        ] {
            let path = root.join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds))
                .unwrap();
            DocumentReader::global().keep_for_test(
                &cache,
                ContentKey::of(bytes),
                read(Format::Email, bytes, &Limits::default()).unwrap(),
            );
        }
        let req = serde_json::from_value(
            json!({"id":"mail-deadline", "command":"grep", "pattern":"needle"}),
        )
        .unwrap();
        // Pause the older mail's input reader after its checked open, while its
        // deadline still leaves time to reply with matches from the newer mail.
        SLOW_MAIL.set(Some("slow.eml"));
        let budget = crate::bounded_io::Budget::after(Duration::from_secs(2));
        let partial =
            crate::bounded_io::with_budget(Some(budget), || super::super::handle_grep(&req, &ctx));
        assert!(
            partial.success,
            "partial reply replaced: {:?}",
            partial.data
        );
        assert_eq!(partial.data["total_matches"], 1, "{:?}", partial.data);
        assert_eq!(partial.data["documents_pending"], 1, "{:?}", partial.data);
        assert_eq!(partial.data["complete"], false);
        assert!(partial.data["matches"][0]["file"]
            .as_str()
            .unwrap()
            .ends_with("fast.eml"));

        let retry = super::super::handle_grep(&req, &ctx);
        assert!(retry.success, "{:?}", retry.data);
        assert_eq!(retry.data["total_matches"], 2, "{:?}", retry.data);
        assert_eq!(retry.data["complete"], true);
    }

    #[test]
    fn document_scan_disclosure_follows_structured_places_not_matching_words() {
        assert!(shows_scan_place(
            &json!({"results":[{"place":"page 4 (iv), scan"}]})
        ));
        assert!(!shows_scan_place(
            &json!({"results":[{"text":"[page 4, scan]","place":"page 4"}]})
        ));
    }

    #[test]
    fn pictures_disclose_unknown_text_separately_and_offer_a_useful_next_call() {
        let mut body = json!({"text": "No matches", "complete": true});
        let mut report = DocumentReport::default();
        report.pictures_without_text = 1;
        disclose(&mut body, &report, Path::new("."));
        assert_eq!(body["pictures_without_text"], 1);
        assert_eq!(body["complete"], false);
        assert!(body.get("documents_pending").is_none());
        let expected = if cfg!(target_os = "macos") {
            "The text in 1 picture isn't known yet, so a match there isn't listed. Search with include \"*.{jpg,jpeg,png,webp,tif,tiff,heic,heif}\" to read them, newest first."
        } else {
            "The text in 1 picture isn't known yet, so a match there isn't listed. Search with include \"*.{jpg,jpeg,png,webp,tif,tiff}\" to read them, newest first."
        };
        assert!(body["text"].as_str().unwrap().ends_with(expected));

        let mut body = json!({"text": "Some matches"});
        report.pictures_without_text = 0;
        report.pictures_to_continue = 40;
        disclose(&mut body, &report, Path::new("."));
        assert_eq!(body["pictures_without_text"], 40);
        assert!(body["text"].as_str().unwrap().ends_with(
            "The text in 40 more pictures isn't known yet. Repeat the search to go on."
        ));
    }

    #[test]
    fn document_grep_opens_unlisted_email_once_with_saved_text() {
        use aft_documents::{read, DocumentReader, Limits};
        use aft_store::ContentKey;

        let dir = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(dir.path());
        let mail = root.join("receipt.eml");
        let bytes = b"Subject: Invoice\n\nInvoice issued backlogitem.\n";
        std::fs::write(&mail, bytes).unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = crate::test_context(
            crate::context::default_language_provider_factory(),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(storage.path().to_path_buf()),
                ..Default::default()
            },
        );
        DocumentReader::global().keep_for_test(
            &crate::root_cache::cache_root(&ctx.config()),
            ContentKey::of(bytes),
            read(Format::Email, bytes, &Limits::default()).unwrap(),
        );
        let req = serde_json::from_value(json!({
            "id": "unlisted-mail-grep", "command": "grep", "path": root, "pattern": "backlogitem"
        }))
        .unwrap();
        let opens = crate::project_content::Probe::new(&root);
        let result = super::super::handle_grep(&req, &ctx);
        assert!(result.success, "{result:?}");
        assert_eq!(result.data["total_matches"], 1, "{result:?}");
        assert_eq!(opens.paths(), [mail]);
    }

    #[cfg(unix)]
    #[test]
    fn document_grep_only_rejects_a_stamp_matching_local_regular_file_without_opening_it() {
        use aft_documents::{read, DocumentReader, Limits};
        use aft_store::ContentKey;
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(dir.path());
        let storage = tempfile::tempdir().unwrap();
        let ctx = crate::test_context(
            crate::context::default_language_provider_factory(),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(storage.path().to_path_buf()),
                ..Default::default()
            },
        );
        let [unchanged, replaced, size, time, closed, cloud] =
            ["unchanged", "replaced", "size", "time", "closed", "cloud"]
                .map(|name| root.join(format!("{name}.eml")));
        let saved = b"Subject: Invoice\n\nInvoice issued backlogitem.\n";
        let changed = b"Subject: Invoice\n\nThe invoice says unusualquartz.\n";
        let cache = crate::root_cache::cache_root(&ctx.config());
        for bytes in [saved.as_slice(), changed.as_slice()] {
            DocumentReader::global().keep_for_test(
                &cache,
                ContentKey::of(bytes),
                read(Format::Email, bytes, &Limits::default()).unwrap(),
            );
        }
        for path in [&unchanged, &replaced, &size, &time, &closed, &cloud] {
            std::fs::write(path, saved).unwrap();
        }
        let grep = |pattern| {
            let req = serde_json::from_value(json!({
                "id": "stamp-only-rejection", "command": "grep", "path": root,
                "pattern": pattern, "include": "*.eml"
            }))
            .unwrap();
            super::super::handle_grep(&req, &ctx)
        };
        let initial = grep("backlogitem");
        assert!(initial.success, "{initial:?}");
        assert_eq!(initial.data["total_matches"], 6, "{initial:?}");
        let list = aft_index::document_list::DocumentList::load(&cache, &root);
        for path in [&unchanged, &replaced, &size, &time, &closed, &cloud] {
            assert!(
                list.known(
                    path.strip_prefix(&root).unwrap(),
                    &NativeStat::read(path).unwrap()
                )
                .is_some(),
                "no usable saved stamp for {path:?}"
            );
        }

        let elsewhere = tempfile::NamedTempFile::new_in(&root).unwrap();
        std::fs::write(elsewhere.path(), saved).unwrap();
        elsewhere.persist(&replaced).unwrap();
        std::fs::write(&size, changed).unwrap();
        std::fs::File::open(&time)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        let _closed = aft_db::read_fence::read_deny_guard(std::slice::from_ref(&closed), &root);
        let _cloud = aft_base::cloud_files::test_support::mark_cloud_only(&cloud);
        let opens = crate::project_content::Probe::new(&root);
        let result = grep("unusualquartz");
        assert!(result.success, "{result:?}");
        assert_eq!(result.data["total_matches"], 1, "{result:?}");
        assert_eq!(result.data["cloud_only"]["count"], 1, "{result:?}");
        assert_eq!(result.data["files_searched"], 4, "{result:?}");
        let opened = opens.paths();
        for path in [&replaced, &time, &size] {
            assert!(opened.contains(path), "unchecked {path:?}: {opened:?}");
        }
        for path in [&unchanged, &closed, &cloud] {
            assert!(!opened.contains(path), "opened {path:?}: {opened:?}");
        }

        // Walk discovery can omit a link. Exercise both admission paths on
        // the link itself so the fixture does not depend on enumerating it.
        let link = root.join("link.eml");
        std::os::unix::fs::symlink(&unchanged, &link).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        assert!(stamp_path(&link, deadline).unwrap().is_none());
        assert_eq!(opens.paths(), opened);
        let through_handle = stamp(&link, deadline).unwrap().unwrap();
        assert!(!through_handle.regular_leaf);
        assert_eq!(through_handle.stamp, NativeStat::read(&unchanged).unwrap());
        assert_eq!(opens.paths().last(), Some(&link));
    }

    #[test]
    fn document_grep_counts_but_never_opens_a_cloud_document_even_when_named() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(dir.path());
        let cloud = root.join("cloud.docx");
        std::fs::write(&cloud, b"PK\x03\x04needle").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let _cloud = aft_base::cloud_files::test_support::mark_cloud_only(&cloud);
        let opens = crate::project_content::Probe::new(&root);
        for path in [&root, &cloud] {
            let req = serde_json::from_value(json!({
                "id": "cloud-doc-grep", "command": "grep", "path": path, "pattern": "needle"
            }))
            .unwrap();
            let result = super::super::handle_grep(&req, &ctx);
            assert!(result.success, "{result:?}");
            assert_eq!(result.data["cloud_only"]["count"], 1, "{result:?}");
            assert_eq!(result.data["complete"], false, "{result:?}");
            assert_eq!(result.data["total_matches"], 0, "{result:?}");
        }
        assert!(!opens.paths().contains(&cloud));
    }
}
