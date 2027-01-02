//! The text a mutation works on, and how to save a proved document replacement.

use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use aft_base::line_changes::{LineChange, LineChanges};
use aft_documents::{
    DocumentReader, DocumentText, EditAuthor, EditRefusal, EditRequest, EditedDocument, Format,
};
use aft_store::ContentKey;
use serde_json::{json, Value};

use crate::context::AppContext;
use crate::edit::{self, EditObservation};
use crate::error::AftError;
use crate::protocol::{RawRequest, Response};

use super::document::{self, Input, Mode, Opened, Outcome};
use super::document_author::{self, PendingAuthor};

pub(super) enum ReadError {
    Io(io::Error),
    Refused(AftError),
}

impl ReadError {
    pub(super) fn response(&self, req: &RawRequest, file: &str) -> Response {
        match self {
            Self::Io(error) => edit::text_target::refusal(error).map_or_else(
                || Response::error(&req.id, "file_not_found", format!("{file}: {error}")),
                |error| Response::from_error(&req.id, error),
            ),
            Self::Refused(error) => Response::from_error(&req.id, error),
        }
    }
}

pub(super) struct Source {
    pub text: String,
    pub observation: EditObservation,
    pub document: Option<Document>,
}

pub(super) struct Document {
    reading: Arc<DocumentText>,
    bytes: Arc<[u8]>,
}

/// The caller has already authorized the named write. This open uses the same
/// content guard as read, but must not ask about outside access a second time.
pub(super) fn read(ctx: &AppContext, path: &Path) -> Result<Source, ReadError> {
    read_checked(ctx, path, |_| Ok(()))
}

/// A patch can require the reopened bytes to match what its previous hunk installed.
pub(super) fn read_checked(
    ctx: &AppContext,
    path: &Path,
    check_bytes: impl FnOnce(&[u8]) -> Result<(), AftError>,
) -> Result<Source, ReadError> {
    let input = if Format::from_name(path).is_some() {
        crate::bounded_io::run(path, None, |path| {
            let opened = Opened::open(&path, true, |_| Ok(()))?;
            let Some(input) = opened.prepare()? else {
                return Ok(None);
            };
            // Get the current stat after the read so hydrating a cloud-only
            // file doesn't look like somebody else's save.
            Ok(Some((input, opened.file().metadata()?, opened.identity())))
        })
        .map_err(ReadError::Io)?
    } else {
        None
    };
    if let Some((input, metadata, identity)) = input {
        check_bytes(&input.bytes).map_err(ReadError::Refused)?;
        check_editable(input.format, path).map_err(ReadError::Refused)?;
        if input.oversized {
            return Err(ReadError::Refused(refused(EditRefusal::Limit)));
        }
        let bytes = Arc::from(input.bytes.as_slice());
        let observation =
            EditObservation::from_opened_document(path, metadata, identity, Arc::clone(&bytes))
                .map_err(ReadError::Refused)?;
        observation.check(path).map_err(ReadError::Refused)?;
        let reading = load(ctx, input).map_err(ReadError::Refused)?;
        if let Some(reason) = EditRefusal::from_sheet_preview(&reading) {
            return Err(ReadError::Refused(refused(reason)));
        }
        return Ok(Source {
            text: reading.text.clone(),
            observation,
            document: Some(Document { reading, bytes }),
        });
    }
    let (bytes, observation) = edit::read_edit_bytes(path).map_err(ReadError::Io)?;
    check_bytes(&bytes).map_err(ReadError::Refused)?;
    if let Some(format) = Format::detect(path, &bytes[..bytes.len().min(aft_documents::HEAD_BYTES)])
    {
        check_editable(format, path).map_err(ReadError::Refused)?;
    }
    edit::text_target::require_text(path, &bytes).map_err(ReadError::Refused)?;
    let text = std::str::from_utf8(&bytes)
        .expect("text target was checked")
        .to_owned();
    Ok(Source {
        text,
        observation,
        document: None,
    })
}

pub(super) fn load(ctx: &AppContext, input: Input) -> Result<Arc<DocumentText>, AftError> {
    let root = crate::root_cache::cache_root(&ctx.config());
    match input.resolve(&root, Mode::Read(document::deadline())) {
        Outcome::Text(text) => Ok(text),
        Outcome::Pending => Err(refused(
            "This document is still being read. Try the edit again.",
        )),
        Outcome::Error(error) => Err(refused(EditRefusal::from(error))),
    }
}

/// A character edit keeps a paragraph only if its entire line, including the
/// boundary with its neighbors, was copied to an entire line of the result.
pub(super) fn changed_lines(
    old: &str,
    new: &str,
    edits: impl IntoIterator<Item = (Range<usize>, usize)>,
) -> Vec<LineChange> {
    fn offsets(text: &str) -> Vec<usize> {
        let mut bytes = 0;
        std::iter::once(0)
            .chain(text.split_inclusive('\n').map(|line| {
                bytes += line.len();
                bytes
            }))
            .collect()
    }
    let old = offsets(old);
    let new = offsets(new);
    let mut changes = LineChanges::default();
    let (mut a, mut b) = (0, 0);
    let end = *old.last().unwrap_or(&0);
    for (range, written) in edits.into_iter().chain(std::iter::once((end..end, 0))) {
        let first = old.partition_point(|&offset| offset < a);
        for i in first..old.len() - 1 {
            if old[i + 1] > range.start {
                break;
            }
            let start = b + (old[i] - a);
            let end = b + (old[i + 1] - a);
            if let Ok(j) = new.binary_search(&start) {
                if new.get(j + 1) == Some(&end) {
                    changes.keep(i, j);
                }
            }
        }
        b += range.start - a + written;
        a = range.end;
    }
    changes.finish(old.len() - 1, new.len() - 1)
}

pub(super) fn refused(reason: impl ToString) -> AftError {
    AftError::InvalidRequest {
        message: reason.to_string(),
    }
}

pub(super) fn check_new_target(path: &Path) -> Result<(), AftError> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if matches!(
        extension.to_ascii_lowercase().as_str(),
        "docx" | "xlsx" | "pptx" | "pdf" | "odt" | "ott" | "odp" | "otp" | "ods" | "epub"
    ) {
        return Err(refused("AFT can't create this kind of document from plain text. Create the document in its own app first."));
    }
    Ok(())
}

pub(super) fn check_plain_operation(path: &Path, bytes: &[u8]) -> Result<(), AftError> {
    if let Some(format) = Format::detect(path, &bytes[..bytes.len().min(aft_documents::HEAD_BYTES)])
    {
        return Err(refused(if matches!(format, Format::Word | Format::Excel) {
            "Use edit or patch on the text that read shows for this document."
        } else {
            "AFT can read this file, but not change it yet."
        }));
    }
    Ok(())
}

/// A tool that cannot edit documents only needs their identifying header bytes.
pub(super) fn check_plain_path(path: &Path) -> Result<(), AftError> {
    if Format::from_name(path).is_none() {
        return Ok(());
    }
    let head = crate::bounded_io::run(path, None, |path| {
        let opened = Opened::open(&path, true, |_| Ok(()))?;
        document::head(&mut opened.file())
    })
    .map_err(|error| AftError::IoError {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    check_plain_operation(path, &head)
}

fn check_editable(format: Format, path: &Path) -> Result<(), AftError> {
    if !matches!(format, Format::Word | Format::Excel) {
        return Err(refused(EditRefusal::ReadOnlyFormat));
    }
    check_office_lock(path)
}

pub(super) fn check_office_lock(path: &Path) -> Result<(), AftError> {
    aft_base::office_lock::check_office_lock(path, aft_base::office_lock::OfficeWrite::Edit)
}

impl Document {
    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(super) fn for_preview(edited: EditedDocument) -> Self {
        Self {
            reading: Arc::new(edited.text),
            bytes: edited.bytes.into(),
        }
    }

    pub(super) fn prepare(
        &self,
        path: &Path,
        new: &str,
        changes: &[LineChange],
        author: Option<&mut PendingAuthor>,
    ) -> Result<EditedDocument, AftError> {
        if let Some(reason) = EditRefusal::from_sheet_preview(&self.reading) {
            return Err(refused(reason));
        }
        check_office_lock(path)?;
        // The reader ends the last paragraph or table row with a newline,
        // even when an append body did not include that display separator.
        let terminated;
        let new = if !new.is_empty() && !new.ends_with('\n') {
            terminated = format!("{new}\n");
            terminated.as_str()
        } else {
            new
        };
        // Word writes the local time and still ends it with Z.
        let date = format!("{}Z", aft_base::local_time::now());
        let deadline = document::deadline();
        let prepare = |name: Option<&str>| {
            let mut request = EditRequest::new(&self.reading.text, new).with_line_changes(changes);
            if let Some(name) = name {
                request = request.with_author(EditAuthor { name, date: &date });
            }
            DocumentReader::global().edit(
                self.reading.format,
                self.bytes.to_vec(),
                request,
                deadline,
            )
        };
        let answer = match author
            .filter(|_| self.reading.format == Format::Word && document_author::available())
        {
            Some(author) => match prepare(author.known()) {
                Err(EditRefusal::TrackingOn) => {
                    // The isolated reader has checked tracking and planned the change.
                    prepare(Some(author.resolve(deadline)))
                }
                answer => answer,
            },
            None => prepare(Some(document_author::DEFAULT)),
        };
        answer
            .map_err(refused)?
            .ok_or_else(|| refused(EditRefusal::ReaderEnded))
    }
}

/// A refused edit never reaches history. For a proved replacement, history
/// and the final comparison both use the original file bytes, not its text.
pub(super) fn write_admitted(
    ctx: &AppContext,
    path: &Path,
    observation: &EditObservation,
    edited: &EditedDocument,
    snapshot: impl FnOnce() -> Result<(), AftError>,
) -> Result<Vec<String>, AftError> {
    observation.check(path)?;
    check_office_lock(path)?;
    crate::backup::with_expected_content(&edited.bytes, snapshot)?;

    let mut mutation = crate::runtime_drain::record_leaf_file_mutation(ctx, [path]);
    let _intent = crate::write_intent::record_paths([path]);
    let write = edit::guarded::replace_bytes_seen(path, &edited.bytes, observation.seen(), || {
        check_office_lock(path)
    })
    .map_err(|error| match error {
        edit::guarded::ReplaceError::Changed(error) => error,
        edit::guarded::ReplaceError::Failed(error) => AftError::IoError {
            path: path.display().to_string(),
            message: error.to_string(),
        },
    })?;
    keep(ctx, edited);
    mutation.writes_finished();
    Ok(write.warnings)
}

pub(super) fn keep(ctx: &AppContext, edited: &EditedDocument) {
    let root = crate::root_cache::cache_root(&ctx.config());
    DocumentReader::global().keep(&root, ContentKey::of(&edited.bytes), edited.text.clone());
}

const DOCUMENT_PLACE_PREVIEW_LIMIT: usize = 24;

pub(super) fn attach_report(result: &mut Value, original: &Document, edited: &EditedDocument) {
    result["document_edit"] = json!(true);
    if !edited.notes.is_empty() {
        result["document_notes"] = json!(edited
            .notes
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>());
        result["document_edit_notes"] = json!(edited.notes);
    }
    let diff = edit::construct_diff(&original.reading.text, &edited.text.text);
    let mut places = Vec::new();
    for row in diff.iter_all_changes() {
        let (doc, other, old, line) = match row.tag() {
            similar::ChangeTag::Delete => (
                original.reading.as_ref(),
                &edited.text,
                true,
                row.old_index(),
            ),
            similar::ChangeTag::Insert => (
                &edited.text,
                original.reading.as_ref(),
                false,
                row.new_index(),
            ),
            similar::ChangeTag::Equal => continue,
        };
        let Some(line) = line.and_then(|index| u32::try_from(index + 1).ok()) else {
            continue;
        };
        let Some(part) = doc.part_at(line) else {
            continue;
        };
        if places.len() == DOCUMENT_PLACE_PREVIEW_LIMIT {
            result["document_places_truncated"] = json!(true);
            break;
        }
        let cell = document::cells::edit_place(doc, other, line);
        let place = document::bounded_label(cell.as_deref().unwrap_or(&part.label), 128);
        places.push(json!({"line":line,"side":if old {"old"} else {"new"},"place":place}));
    }
    if !places.is_empty() {
        result["document_places"] = json!(places);
    }
}

/// Complete an already matched single-file edit or preview.
pub(super) fn finish(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    file: &str,
    op_id: &str,
    description: &str,
    document: &Document,
    observation: &EditObservation,
    (new, changes): (&str, &[LineChange]),
    mut result: Value,
) -> Response {
    let old = &document.reading.text;
    let preview = edit::wants_preview(&req.params);
    if old == new {
        if !preview {
            return edit::unchanged_edit_response(&req.id, file);
        }
        result["no_op"] = json!(true);
        super::edit_approval::attach_preview_diff(&mut result, &req.params, file, old, new);
        return Response::success(&req.id, result);
    }
    let mut author = PendingAuthor::default();
    let edited = match document.prepare(path, new, changes, (!preview).then_some(&mut author)) {
        Ok(edited) => edited,
        Err(error) => return Response::from_error(&req.id, &error),
    };
    if preview {
        super::edit_approval::attach_preview_diff(
            &mut result,
            &req.params,
            file,
            old,
            &edited.text.text,
        );
    } else {
        edit::mutation::before_check(path);
        let _locks = edit::mutation::lock_files(&[path]);
        let mut backup_id = None;
        let written = write_admitted(ctx, path, observation, &edited, || {
            backup_id = edit::snapshot_observed_admitted(
                ctx,
                req.session(),
                path,
                description,
                Some(op_id),
                observation,
            )?;
            Ok(())
        });
        let warnings = match written {
            Ok(warnings) => warnings,
            Err(error) => {
                ctx.backup()
                    .lock()
                    .discard_operation_entries(req.session(), op_id);
                return Response::from_error(&req.id, &error);
            }
        };
        if let Some(id) = backup_id {
            result["backup_id"] = json!(id);
        }
        if !warnings.is_empty() {
            result["write_warnings"] = json!(warnings);
        }
        edit::attach_backup_skipped_reason(&mut result, ctx, req.session(), op_id, Some(path));
        let mut budget = edit::DiffBudget::new(2);
        let (patch, info) =
            edit::response_diff(&req.params, file, old, &edited.text.text, &mut budget);
        result["metadata"] = json!({"diff":patch});
        result["diff"] = info;
        budget.finish(&mut result);
        edit::report_file(file, None, Some(old), Some(&edited.text.text), "modified");
    }
    attach_report(&mut result, document, &edited);
    Response::success(&req.id, result)
}
