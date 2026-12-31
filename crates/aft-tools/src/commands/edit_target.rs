//! The text a mutation works on, and how to save a proved document replacement.

use std::io;
use std::path::Path;
use std::sync::Arc;

use aft_documents::{
    DocumentReader, DocumentText, EditRefusal, EditRequest, EditedDocument, Format,
};
use aft_store::ContentKey;
use serde_json::{json, Value};

use crate::context::AppContext;
use crate::edit::{self, EditObservation};
use crate::error::AftError;
use crate::protocol::{RawRequest, Response};

use super::document::{self, Input, Mode, Opened, Outcome};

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
    let input = if Format::from_name(path).is_some() {
        crate::bounded_io::run(path, None, |path| {
            let seen = edit::mutation::Version::without_content(&path);
            let input = Opened::open(&path, true, |_| Ok(()))?.prepare()?;
            Ok(input.map(|input| (input, seen)))
        })
        .map_err(ReadError::Io)?
    } else {
        None
    };
    if let Some((input, seen)) = input {
        check_editable(input.format, path).map_err(ReadError::Refused)?;
        if input.oversized {
            return Err(ReadError::Refused(refused(EditRefusal::Limit)));
        }
        let bytes = Arc::from(input.bytes.as_slice());
        let observation = EditObservation::from_bytes(seen, Arc::clone(&bytes));
        observation.check(path).map_err(ReadError::Refused)?;
        let reading = load(ctx, input).map_err(ReadError::Refused)?;
        return Ok(Source {
            text: reading.text.clone(),
            observation,
            document: Some(Document { reading, bytes }),
        });
    }
    let (bytes, observation) = edit::read_edit_bytes(path).map_err(ReadError::Io)?;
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

fn load(ctx: &AppContext, input: Input) -> Result<Arc<DocumentText>, AftError> {
    let root = crate::root_cache::cache_root(&ctx.config());
    match input.resolve(&root, Mode::Read(document::deadline())) {
        Outcome::Text(text) => Ok(text),
        Outcome::Pending => Err(refused(
            "This document is still being read. Try the edit again.",
        )),
        Outcome::Error(error) => Err(refused(EditRefusal::from(error))),
    }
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
        "docx" | "xlsx" | "pptx" | "pdf" | "odt" | "ods" | "epub"
    ) {
        return Err(refused("AFT can't create this kind of document from plain text. Create the document in its own app first."));
    }
    Ok(())
}

fn check_editable(format: Format, path: &Path) -> Result<(), AftError> {
    if !matches!(format, Format::Word | Format::Excel) {
        return Err(refused(EditRefusal::ReadOnlyFormat));
    }
    check_office_lock(format, path)
}

fn check_office_lock(format: Format, path: &Path) -> Result<(), AftError> {
    if let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) {
        for lock in aft_documents::lock_file_beside(leaf) {
            let program = if lock.to_string_lossy().starts_with(".~lock.") {
                "LibreOffice"
            } else if format == Format::Word {
                "Word"
            } else {
                "Excel"
            };
            match std::fs::symlink_metadata(parent.join(lock)) {
                Ok(_) => return Err(refused(format!(
                    "{} is open in {program}. Close it there first; otherwise {program} would overwrite the change.",
                    leaf.to_string_lossy(),
                ))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(refused(format!("Couldn't check whether {} is open: {error}", leaf.to_string_lossy()))),
            }
        }
    }
    Ok(())
}

impl Document {
    pub(super) fn prepare(&self, path: &Path, new: &str) -> Result<EditedDocument, AftError> {
        check_office_lock(self.reading.format, path)?;
        DocumentReader::global()
            .edit(
                self.reading.format,
                self.bytes.to_vec(),
                EditRequest {
                    old: &self.reading.text,
                    new,
                },
                document::deadline(),
            )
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
    let format = edited.text.format;
    observation.check(path)?;
    check_office_lock(format, path)?;
    crate::backup::with_expected_content(&edited.bytes, snapshot)?;

    let mut mutation = crate::runtime_drain::record_leaf_file_mutation(ctx, [path]);
    let _intent = crate::write_intent::record_paths([path]);
    let write = edit::guarded::replace_bytes_seen(path, &edited.bytes, observation.seen(), || {
        check_office_lock(format, path)
    })
    .map_err(|error| match error {
        edit::guarded::ReplaceError::Changed(error) => error,
        edit::guarded::ReplaceError::Failed(error) => AftError::IoError {
            path: path.display().to_string(),
            message: error.to_string(),
        },
    })?;
    mutation.writes_finished();
    let root = crate::root_cache::cache_root(&ctx.config());
    DocumentReader::global().keep(&root, ContentKey::of(&edited.bytes), edited.text.clone());
    Ok(write.warnings)
}

pub(super) fn attach_notes(result: &mut Value, edited: &EditedDocument) {
    if !edited.notes.is_empty() {
        result["document_notes"] = json!(edited
            .notes
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>());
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
    new: &str,
    mut result: Value,
) -> Response {
    let old = &document.reading.text;
    let preview = edit::wants_preview(&req.params);
    if old == new {
        if !preview {
            return edit::unchanged_edit_response(&req.id, file);
        }
        result["no_op"] = json!(true);
        edit::attach_preview_diff(&mut result, &req.params, file, old, new);
        return Response::success(&req.id, result);
    }
    let edited = match document.prepare(path, new) {
        Ok(edited) => edited,
        Err(error) => return Response::from_error(&req.id, &error),
    };
    if preview {
        edit::attach_preview_diff(&mut result, &req.params, file, old, &edited.text.text);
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
        edit::attach_edit_diff(&mut result, &req.params, file, old, &edited.text.text);
    }
    attach_notes(&mut result, &edited);
    Response::success(&req.id, result)
}
