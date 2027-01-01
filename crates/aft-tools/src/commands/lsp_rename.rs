use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use aft_base::call_places;
use lsp_types::{
    DocumentChangeOperation, DocumentChanges, OneOf, Range, RenameParams, TextDocumentEdit,
    WorkspaceEdit,
};
use serde::Deserialize;

use super::content_target::validate_content_path;
use crate::backup::CapturedRegularFile;
use crate::commands::multi_file::{
    delete_rollback_checkpoint, discard_undo_steps_except, save_rollback_checkpoint, UnwrittenSteps,
};
use crate::context::AppContext;
use crate::edit::guarded::{ReplaceError, ReplacedFiles};
use crate::edit::mutation;
use crate::error::AftError;
use crate::lsp::manager::SentTexts;
use crate::lsp::position::{build_text_document_position, uri_to_path};
use crate::lsp::LspError;
use crate::protocol::{RawRequest, Response};

#[derive(Debug, Deserialize)]
struct LspRenameCommandParams {
    file: String,
    line: u32,
    character: u32,
    new_name: String,
}

#[derive(Debug, Clone, PartialEq)]
struct PendingTextEdit {
    range: Range,
    new_text: String,
}

#[derive(Debug)]
struct FileChange {
    file: PathBuf,
    edits: usize,
    /// What the person should know about how the file was written.
    warnings: Vec<String>,
}

struct RenameRollback {
    checkpoint_name: Option<String>,
    op_id: String,
    files: Vec<PathBuf>,
    captures: HashMap<PathBuf, CapturedRegularFile>,
}

/// Handle the `lsp_rename` command.
/// Renames a symbol across the workspace via LSP, applying all changes atomically.
///
/// Params:
///   - `file` (string, required) — source file path
///   - `line` (integer, required, 1-based) — cursor line
///   - `character` (integer, required, 1-based) — cursor column
///   - `new_name` (string, required) — replacement symbol name
pub fn handle_lsp_rename(req: &RawRequest, ctx: &AppContext) -> Response {
    let params = match serde_json::from_value::<LspRenameCommandParams>(req.params.clone()) {
        Ok(params) => params,
        Err(err) => {
            return Response::error(
                &req.id,
                "invalid_request",
                format!("lsp_rename: invalid params: {err}"),
            );
        }
    };

    if params.line == 0 {
        return Response::error(
            &req.id,
            "invalid_request",
            "lsp_rename: 'line' must be >= 1",
        );
    }

    if params.character == 0 {
        return Response::error(
            &req.id,
            "invalid_request",
            "lsp_rename: 'character' must be >= 1",
        );
    }

    if params.new_name.is_empty() {
        return Response::error(
            &req.id,
            "invalid_request",
            "lsp_rename: 'new_name' must not be empty",
        );
    }

    let file_path = match validate_content_path(ctx, &req.id, Path::new(&params.file)) {
        Ok(path) => path,
        Err(resp) => return resp,
    };
    let named = ctx.resolve_relative_path(Path::new(&params.file));
    let opened_path = if named.is_symlink()
        && std::fs::canonicalize(&named)
            .is_ok_and(|target| crate::path_identity::normalize_path(&target) == file_path)
    {
        &named
    } else {
        &file_path
    };

    let server_keys = {
        let config = ctx.config();
        match crate::lsp::manager::ensure_file_open_unlocked(|| ctx.lsp(), opened_path, &config) {
            Ok(keys) => keys,
            Err(err) => {
                return Response::error(
                    &req.id,
                    "lsp_error",
                    format!("lsp_rename: failed to open file: {err}"),
                );
            }
        }
    };

    if server_keys.is_empty() {
        return Response::error(
            &req.id,
            "no_server",
            "lsp_rename: no LSP server available for this file",
        );
    }

    let canonical_path = match std::fs::canonicalize(&file_path) {
        Ok(path) => path,
        Err(err) => {
            return Response::error(
                &req.id,
                "lsp_error",
                format!("lsp_rename: cannot canonicalize path: {err}"),
            );
        }
    };

    let position_params =
        match build_text_document_position(&canonical_path, params.line, params.character) {
            Ok(position) => position,
            Err(err) => {
                return Response::error(
                    &req.id,
                    "lsp_error",
                    format!("lsp_rename: failed to build position: {err}"),
                );
            }
        };

    let rename_params = RenameParams {
        text_document_position: position_params,
        new_name: params.new_name,
        work_done_progress_params: Default::default(),
    };

    ctx.lsp().drain_events();

    let config = ctx.config();
    let Some(result) = crate::lsp::manager::send_rename_unlocked(
        || ctx.lsp(),
        &canonical_path,
        &config,
        rename_params,
    ) else {
        return Response::error(
            &req.id,
            "no_server",
            "lsp_rename: no active LSP client for file",
        );
    };

    let (workspace_edit, sent_texts) = match result {
        Ok((Some(edit), sent_texts)) => (edit, sent_texts),
        Ok((None, _)) => {
            return Response::error(&req.id, "lsp_error", "rename failed: LSP returned no edits");
        }
        Err(err) => {
            return Response::error(&req.id, "lsp_error", format!("rename failed: {err}"));
        }
    };

    apply_rename_response(&workspace_edit, &sent_texts, ctx, req.session(), &req.id)
}

fn apply_rename_response(
    workspace_edit: &WorkspaceEdit,
    sent_texts: &SentTexts,
    ctx: &AppContext,
    session: &str,
    req_id: &str,
) -> Response {
    let op_id = crate::backup::new_op_id();
    match apply_workspace_edit(workspace_edit, sent_texts, ctx, session, req_id, &op_id) {
        Ok(changes) => {
            let total_files = changes.len();
            let total_edits: usize = changes.iter().map(|change| change.edits).sum();
            let changes_json: Vec<serde_json::Value> = changes
                .iter()
                .map(|change| {
                    let mut entry = serde_json::json!({
                        "file": change.file.display().to_string(),
                        "edits": change.edits,
                    });
                    if !change.warnings.is_empty() {
                        entry["warnings"] = serde_json::json!(change.warnings);
                    }
                    entry
                })
                .collect();

            let mut result = serde_json::json!({
                "renamed": true,
                "changes": changes_json,
                "total_files": total_files,
                "total_edits": total_edits,
            });
            crate::edit::attach_backup_skipped_reason(&mut result, ctx, session, &op_id, None);
            Response::success(req_id, result)
        }
        Err(resp) => resp,
    }
}

fn apply_workspace_edit(
    edit: &WorkspaceEdit,
    sent_texts: &SentTexts,
    ctx: &AppContext,
    session: &str,
    req_id: &str,
    op_id: &str,
) -> Result<Vec<FileChange>, Response> {
    let file_changes = collect_workspace_edit_changes(edit, sent_texts, ctx, req_id)?;
    if file_changes.is_empty() {
        return Err(Response::error(
            req_id,
            "lsp_error",
            "rename failed: workspace edit did not contain any text edits",
        ));
    }

    let _mutation = crate::runtime_drain::record_file_mutation(
        ctx,
        file_changes.keys().map(|path| path.as_path()),
    );
    let failed =
        |err: LspError| Response::error(req_id, "lsp_error", format!("rename failed: {err}"));
    // Checked before anything is saved: a full undo history or checkpoint
    // list would otherwise lose an older entry to a rename that never ran.
    let captures = capture_affected_files(&file_changes).map_err(failed)?;
    for path in file_changes.keys() {
        let bytes = match captures.get(path) {
            Some(capture) => Cow::Borrowed(capture.bytes()),
            None => Cow::Owned(
                mutation::read_regular(path)
                    .map_err(LspError::Io)
                    .map_err(failed)?,
            ),
        };
        crate::edit::text_target::require_text(path, &bytes)
            .map_err(|error| Response::from_error(req_id, &error))?;
    }
    if let Some(changed) = find_stale_file(&file_changes, &captures, sent_texts) {
        return Err(stale_file_response(ctx, req_id, changed));
    }
    let rollback =
        snapshot_affected_files(&file_changes, captures, session, ctx, op_id).map_err(failed)?;
    // Saving reads a file again that was written in the meantime.
    if let Some(changed) = find_stale_file(&file_changes, &rollback.captures, sent_texts) {
        ctx.backup()
            .lock()
            .discard_operation_entries(session, op_id);
        delete_rollback_checkpoint(ctx, session, rollback.checkpoint_name.as_deref());
        return Err(stale_file_response(ctx, req_id, changed));
    }
    let mut replaced = ReplacedFiles::default();
    let result = apply_collected_changes(&file_changes, &rollback.captures, ctx, &mut replaced);

    match result {
        Ok(changes) => {
            delete_rollback_checkpoint(ctx, session, rollback.checkpoint_name.as_deref());
            Ok(changes)
        }
        Err(err) => {
            let outcome = rollback_rename(ctx, session, &rollback, replaced);
            Err(rename_failure_response(
                req_id,
                &err,
                rollback.checkpoint_name.as_deref(),
                &outcome,
            ))
        }
    }
}

/// The first file whose content is no longer the text that the server computed
/// the edits for. The positions in them would now point at other text.
fn find_stale_file<'a>(
    file_changes: &'a BTreeMap<PathBuf, Vec<PendingTextEdit>>,
    captures: &HashMap<PathBuf, CapturedRegularFile>,
    sent_texts: &SentTexts,
) -> Option<&'a Path> {
    file_changes
        .keys()
        .find(|path| match captures.get(*path) {
            Some(capture) => !sent_texts.is_current(path, capture.bytes()),
            None => !call_places::read(path).is_ok_and(|bytes| sent_texts.is_current(path, &bytes)),
        })
        .map(PathBuf::as_path)
}

fn stale_file_response(ctx: &AppContext, req_id: &str, path: &Path) -> Response {
    // Give the server the current text, so that a new rename can succeed.
    if let Ok(content) = call_places::read_to_string(path) {
        ctx.lsp_notify_file_changed(path, &content);
    }
    let error = AftError::FileChangedSinceRead {
        path: path.display().to_string(),
    };
    Response::error(req_id, error.code(), error.to_string())
}

fn rename_failure_response(
    req_id: &str,
    error: &LspError,
    checkpoint: Option<&str>,
    outcome: &super::rollback_outcome::RollbackOutcome,
) -> Response {
    let mut data = serde_json::json!({});
    outcome.append_to(&mut data, checkpoint);
    Response::error_with_data(
        req_id,
        "lsp_error",
        outcome.failure_message(&format!("rename failed: {error}"), checkpoint),
        data,
    )
}

fn collect_workspace_edit_changes(
    edit: &WorkspaceEdit,
    sent_texts: &SentTexts,
    ctx: &AppContext,
    req_id: &str,
) -> Result<BTreeMap<PathBuf, Vec<PendingTextEdit>>, Response> {
    let mut file_changes: BTreeMap<PathBuf, Vec<PendingTextEdit>> = BTreeMap::new();

    if let Some(changes) = &edit.changes {
        for (uri, edits) in changes {
            let path = path_for_uri(uri, sent_texts, ctx, req_id)?;
            let edits = edits.iter().map(|text_edit| PendingTextEdit {
                range: text_edit.range,
                new_text: text_edit.new_text.clone(),
            });
            add_edits(file_changes.entry(path).or_default(), edits.collect());
        }
    }

    if !file_changes.is_empty() {
        return Ok(file_changes);
    }

    let mut add_document = |document_edit: &TextDocumentEdit| {
        let document = &document_edit.text_document;
        let path = path_for_uri(&document.uri, sent_texts, ctx, req_id)?;
        if !sent_texts.has_version(&path, document.version) {
            return Err(stale_file_response(ctx, req_id, &path));
        }
        let edits = document_edit.edits.iter().map(|edit| {
            let text_edit = match edit {
                OneOf::Left(text_edit) => text_edit,
                OneOf::Right(annotated_edit) => &annotated_edit.text_edit,
            };
            PendingTextEdit {
                range: text_edit.range,
                new_text: text_edit.new_text.clone(),
            }
        });
        add_edits(file_changes.entry(path).or_default(), edits.collect());
        Ok(())
    };
    match &edit.document_changes {
        None => {}
        Some(DocumentChanges::Edits(edits)) => {
            for document_edit in edits {
                add_document(document_edit)?;
            }
        }
        Some(DocumentChanges::Operations(operations)) => {
            for operation in operations {
                match operation {
                    DocumentChangeOperation::Edit(document_edit) => add_document(document_edit)?,
                    DocumentChangeOperation::Op(_) => {
                        return Err(Response::error(
                            req_id,
                            "lsp_error",
                            "rename failed: workspace edit contains unsupported file operation",
                        ));
                    }
                }
            }
        }
    }

    Ok(file_changes)
}

/// Add the edits that the reply lists for one name of a file. It can list the
/// file under the name of a link too, with the same edits. Applying those twice
/// would garble the text.
fn add_edits(known: &mut Vec<PendingTextEdit>, edits: Vec<PendingTextEdit>) {
    if known.is_empty() || !edits.iter().all(|edit| known.contains(edit)) {
        known.extend(edits);
    }
}

fn capture_affected_files(
    file_changes: &BTreeMap<PathBuf, Vec<PendingTextEdit>>,
) -> Result<HashMap<PathBuf, CapturedRegularFile>, LspError> {
    let mut captures = HashMap::new();
    for path in file_changes.keys() {
        if let Some(capture) = CapturedRegularFile::read(path).map_err(LspError::Io)? {
            captures.insert(path.clone(), capture);
        }
    }
    Ok(captures)
}

fn snapshot_affected_files(
    file_changes: &BTreeMap<PathBuf, Vec<PendingTextEdit>>,
    mut captures: HashMap<PathBuf, CapturedRegularFile>,
    session: &str,
    ctx: &AppContext,
    op_id: &str,
) -> Result<RenameRollback, LspError> {
    let files = file_changes.keys().cloned().collect::<Vec<_>>();
    let checkpoint_name = save_rollback_checkpoint(
        ctx,
        session,
        format!("lsp_rename-{op_id}"),
        files.clone(),
        &mut captures,
    )
    .map_err(|err| {
        LspError::NotFound(format!(
            "failed to create rollback checkpoint 'lsp_rename-{op_id}': {err}"
        ))
    })?;

    let undo_steps = UnwrittenSteps::new(ctx, session, op_id);
    let snapshot_result = (|| -> Result<(), LspError> {
        let mut backup = ctx.backup().lock();
        for path in &files {
            let result = if let Some(capture) = captures.get(path) {
                backup.snapshot_with_op_from_capture(
                    session,
                    path,
                    "lsp_rename",
                    Some(op_id),
                    capture,
                )
            } else {
                backup.snapshot_with_op(session, path, "lsp_rename", Some(op_id))
            };
            result.map_err(|err| {
                LspError::NotFound(format!("failed to snapshot '{}': {err}", path.display()))
            })?;
        }
        Ok(())
    })();

    if let Err(error) = snapshot_result {
        delete_rollback_checkpoint(ctx, session, checkpoint_name.as_deref());
        return Err(error);
    }
    undo_steps.keep();

    Ok(RenameRollback {
        checkpoint_name,
        op_id: op_id.to_string(),
        files,
        captures,
    })
}

/// Put back the files that still hold what the rename wrote. If that leaves
/// one out, the checkpoint and that file's undo step stay.
fn rollback_rename(
    ctx: &AppContext,
    session: &str,
    rollback: &RenameRollback,
    replaced: ReplacedFiles<'_>,
) -> super::rollback_outcome::RollbackOutcome {
    let paths: Vec<_> = rollback.files.iter().map(PathBuf::as_path).collect();
    let _locks = mutation::lock_files(&paths);
    let _view_intent = crate::write_intent::record_paths(paths.iter().copied());
    let left = replaced.restore(|path, original| {
        if let Ok(original) = std::str::from_utf8(original) {
            ctx.lsp_notify_file_changed(path, original);
        }
    });
    discard_undo_steps_except(ctx, session, &rollback.op_id, paths, &left);
    let outcome = super::rollback_outcome::RollbackOutcome::from_left(&left);
    if outcome.complete() {
        delete_rollback_checkpoint(ctx, session, rollback.checkpoint_name.as_deref());
    }
    outcome
}

fn apply_collected_changes<'a>(
    file_changes: &BTreeMap<PathBuf, Vec<PendingTextEdit>>,
    captures: &'a HashMap<PathBuf, CapturedRegularFile>,
    ctx: &AppContext,
    replaced: &mut ReplacedFiles<'a>,
) -> Result<Vec<FileChange>, LspError> {
    let paths = file_changes
        .keys()
        .map(PathBuf::as_path)
        .collect::<Vec<_>>();
    let _locks = mutation::lock_files(&paths);
    let _view_intent =
        crate::write_intent::record_paths(file_changes.keys().map(|path| path.as_path()));
    let mut results = Vec::with_capacity(file_changes.len());

    for (path, edits) in file_changes {
        // Taken before the text is compared below, so a save after this point
        // is noticed right before the file is replaced.
        let (current, observation) = crate::edit::read_edit_bytes(path).map_err(LspError::Io)?;
        let original: Cow<'a, [u8]> = match captures.get(path) {
            Some(capture) => capture.bytes().into(),
            None => current.to_vec().into(),
        };
        let updated_content = {
            let original = std::str::from_utf8(&original).map_err(|error| {
                LspError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
            })?;
            apply_text_edits(original, edits)?
        };
        let not_replaced = |error: ReplaceError| {
            LspError::Io(std::io::Error::other(format!(
                "{}: {error}",
                path.display()
            )))
        };
        if *current != *original {
            let error = AftError::FileChangedSinceRead {
                path: path.display().to_string(),
            };
            return Err(not_replaced(ReplaceError::Changed(error)));
        }
        let written = replaced
            .replace(
                path,
                original,
                updated_content.as_bytes(),
                observation.seen(),
            )
            .map_err(not_replaced)?;
        ctx.lsp_notify_file_changed(path, &updated_content);

        results.push(FileChange {
            file: path.clone(),
            edits: edits.len(),
            warnings: written.warnings,
        });
    }

    Ok(results)
}

fn apply_text_edits(source: &str, edits: &[PendingTextEdit]) -> Result<String, LspError> {
    if edits.is_empty() {
        return Ok(source.to_owned());
    }
    let mut requested: BTreeMap<u32, std::collections::BTreeSet<u32>> = BTreeMap::new();
    for edit in edits {
        for position in [edit.range.start, edit.range.end] {
            requested
                .entry(position.line)
                .or_default()
                .insert(position.character);
        }
    }
    let positions = resolve_workspace_positions(source, &requested);
    let mut resolved = Vec::with_capacity(edits.len());
    for edit in edits {
        let Some(&start) = positions.get(&(edit.range.start.line, edit.range.start.character))
        else {
            return apply_text_edits_legacy(source, edits);
        };
        let Some(&end) = positions.get(&(edit.range.end.line, edit.range.end.character)) else {
            return apply_text_edits_legacy(source, edits);
        };
        if start > end {
            return apply_text_edits_legacy(source, edits);
        }
        resolved.push((start, end, edit));
    }
    // Stable, so that insertions at one position keep the reply's order.
    resolved.sort_by(|left, right| compare_ranges(&left.2.range, &right.2.range));
    let mut cursor = 0;
    let mut content = String::with_capacity(source.len());
    for (start, end, edit) in resolved {
        // LSP normally supplies non-overlapping baseline ranges. Preserve the
        // previous sequential semantics for malformed overlapping edits rather
        // than changing their result or introducing a new rejection.
        if start < cursor {
            return apply_text_edits_legacy(source, edits);
        }
        content.push_str(&source[cursor..start]);
        content.push_str(&edit.new_text);
        cursor = end;
    }
    content.push_str(&source[cursor..]);
    Ok(content)
}

/// Resolve requested UTF-16 columns in one pass per requested line. Splitting
/// inclusively retains CRLF bytes, and columns inside a surrogate pair still
/// clamp to the beginning of that code point as in the sequential path.
fn resolve_workspace_positions(
    source: &str,
    requested: &BTreeMap<u32, std::collections::BTreeSet<u32>>,
) -> HashMap<(u32, u32), usize> {
    let mut positions = HashMap::new();
    let mut start = 0;
    let mut line_count = 0;
    for (line, segment) in source.split_inclusive('\n').enumerate() {
        #[cfg(test)]
        RENAME_SCAN_BYTES.with(|count| count.set(count.get() + segment.len()));
        line_count = line + 1;
        if let Some(columns) = requested.get(&(line as u32)) {
            let text = segment.strip_suffix('\n').unwrap_or(segment);
            let mut columns = columns.iter().copied().peekable();
            let mut utf16 = 0;
            for (byte, ch) in text.char_indices() {
                #[cfg(test)]
                RENAME_SCAN_BYTES.with(|count| count.set(count.get() + ch.len_utf8()));
                let next = utf16 + ch.len_utf16() as u32;
                while columns.peek().is_some_and(|column| *column < next) {
                    positions.insert((line as u32, columns.next().unwrap()), start + byte);
                }
                utf16 = next;
                if columns.peek().is_none() {
                    break;
                }
            }
            // Oversized columns clamp against the *mutated* line in the old
            // path, so they cannot safely use baseline offsets.
            for column in columns {
                if column == utf16 {
                    positions.insert((line as u32, column), start + text.len());
                }
            }
        }
        start += segment.len();
    }
    if source.is_empty() {
        if let Some(columns) = requested.get(&0) {
            if columns.contains(&0) {
                positions.insert((0, 0), 0);
            }
        }
    } else if source.ends_with('\n') {
        positions.insert((line_count as u32, 0), source.len());
    }
    positions
}

fn apply_text_edits_legacy(source: &str, edits: &[PendingTextEdit]) -> Result<String, LspError> {
    let mut sorted = edits.to_vec();
    // Stable, so that insertions at one position keep the reply's order.
    sorted.sort_by(|left, right| compare_ranges(&left.range, &right.range));

    let mut content = source.to_string();
    for edit in sorted.into_iter().rev() {
        let start =
            line_col_to_byte_lsp(&content, edit.range.start.line, edit.range.start.character)?;
        let end = line_col_to_byte_lsp(&content, edit.range.end.line, edit.range.end.character)?;

        if start > end || end > content.len() {
            return Err(LspError::NotFound(
                "workspace edit contained invalid range".to_string(),
            ));
        }

        content.replace_range(start..end, &edit.new_text);
    }

    Ok(content)
}

fn compare_ranges(left: &Range, right: &Range) -> std::cmp::Ordering {
    (left.start, left.end).cmp(&(right.start, right.end))
}

fn path_for_uri(
    uri: &lsp_types::Uri,
    sent_texts: &SentTexts,
    ctx: &AppContext,
    req_id: &str,
) -> Result<PathBuf, Response> {
    let path = uri_to_path(uri).ok_or_else(|| {
        Response::error(
            req_id,
            "lsp_error",
            format!(
                "rename failed: failed to resolve file path from URI '{}'",
                uri.as_str()
            ),
        )
    })?;
    let path = validate_content_path(ctx, req_id, &path)?;
    if !sent_texts.has_target(uri, &path) {
        let error = AftError::FileChangedSinceRead {
            path: path.display().to_string(),
        };
        return Err(Response::error(req_id, error.code(), error.to_string()));
    }
    Ok(path)
}

fn line_col_to_byte_lsp(source: &str, line: u32, character: u32) -> Result<usize, LspError> {
    let target_line = line as usize;
    let mut line_start = 0;

    // Keep the UTF-16 conversion local, but preserve raw newline bytes by iterating
    // split_inclusive('\n') segments instead of source.lines(); that keeps CRLF offsets accurate.
    for (index, segment) in source.split_inclusive('\n').enumerate() {
        #[cfg(test)]
        RENAME_SCAN_BYTES.with(|count| count.set(count.get() + segment.len()));
        let line_text = segment.strip_suffix('\n').unwrap_or(segment);
        if index == target_line {
            return Ok(line_start + utf16_column_to_byte(line_text, character));
        }
        line_start += segment.len();
    }

    if target_line == 0 && source.is_empty() {
        return Ok(0);
    }

    if target_line == source.lines().count() && source.ends_with('\n') && character == 0 {
        return Ok(source.len());
    }

    Err(LspError::NotFound(format!(
        "line {} is out of bounds for workspace edit",
        line + 1
    )))
}

#[cfg(test)]
thread_local! {
    static RENAME_SCAN_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::Position;

    #[cfg(unix)]
    #[test]
    fn rename_refuses_a_document_whose_link_target_changed() {
        use crate::lsp::registry::ServerKind;
        use std::{
            fs,
            os::unix::fs::{symlink, PermissionsExt},
        };
        for (switched, versioned) in [(false, true), (true, true), (true, false)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let ctx = crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config {
                    project_root: Some(root.clone()),
                    storage_dir: Some(root.join("storage")),
                    ..Default::default()
                },
            );
            let link = root.join("lib.rs");
            let original = root.join("first");
            let different = root.join("second");
            fs::write(
                root.join("Cargo.toml"),
                "[package]\nname='example'\nversion='1.0.0'\n",
            )
            .unwrap();
            fs::write(&original, "fn old() {}\n").unwrap();
            fs::write(&different, "fn log() {}\n").unwrap();
            symlink(&original, &link).unwrap();
            let server = root.join("server.py");
            // Return edits for the document that was opened, even if a build
            // has replaced the source link during the request.
            fs::write(
                &server,
                r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
root = Path(__file__).parent
stdin = sys.stdin.buffer
while True:
    header = stdin.readline()
    if not header: break
    size = int(header.split(b':')[1])
    while stdin.readline().strip(): pass
    msg = json.loads(stdin.read(size))
    method = msg.get('method')
    if method == 'exit': break
    if method == 'textDocument/didOpen':
        doc = msg['params']['textDocument']
    if 'id' not in msg: continue
    reply = None
    if method == 'initialize':
        reply = {'capabilities': {'renameProvider': True, 'textDocumentSync': 1}}
    elif method == 'textDocument/rename':
        uri = msg['params']['textDocument']['uri']
        assert uri == doc['uri'] == (root / 'lib.rs').as_uri()
        assert doc['text'] == 'fn old() {}\n'
        if os.environ['SIMULATE_SWITCH'] == 'yes':
            (root / 'tmp.rs').symlink_to(root / 'second')
            (root / 'tmp.rs').replace(root / 'lib.rs')
        span = {'start':{'line':0,'character':3}, 'end':{'line':0,'character':6}}
        edit = {'range':span,'newText':'new'}
        if os.environ['VERSIONED'] == 'yes':
            reply = {'documentChanges':[{'textDocument':{'uri':uri,'version':doc['version']},
                                         'edits':[edit]}]}
        else:
            reply = {'changes':{uri.replace('lib.rs', '%6cib.rs'):[edit]}}
    data = json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':reply})
    print(f'Content-Length: {len(data)}\r\n\r\n{data}',end='',flush=True)
"#,
            )
            .unwrap();
            fs::set_permissions(&server, fs::Permissions::from_mode(0o700)).unwrap();
            {
                let mut manager = ctx.lsp();
                manager.override_binary(ServerKind::Rust, server);
                manager.set_extra_env("SIMULATE_SWITCH", if switched { "yes" } else { "no" });
                manager.set_extra_env("VERSIONED", if versioned { "yes" } else { "no" });
            }
            let request = serde_json::from_value(serde_json::json!({
                "id":"r", "command":"lsp_rename", "file":link,
                "line":1, "character":4, "new_name":"new",
            }))
            .unwrap();
            let result = handle_lsp_rename(&request, &ctx);
            let _ = ctx.lsp().shutdown_all();
            if !switched {
                assert!(result.success, "{result:?}");
                assert_eq!(fs::read_to_string(&original).unwrap(), "fn new() {}\n");
            } else {
                assert!(!result.success, "{result:?}");
                assert_eq!(result.data["code"], "file_changed_since_read");
                assert_eq!(fs::read_link(&link).unwrap(), different);
                assert_eq!(fs::read_to_string(&original).unwrap(), "fn old() {}\n");
            }
            assert_eq!(fs::read_to_string(&different).unwrap(), "fn log() {}\n");
        }
    }

    /// The new text is written beside the file and then takes its place, so an
    /// interruption leaves the old text or the new one.
    #[cfg(unix)]
    #[test]
    fn a_rename_replaces_each_file_in_one_step() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(dir.path()).unwrap().join("a.rs");
        std::fs::write(&path, "let old = 1;\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: path.parent().map(Path::to_path_buf),
                ..Default::default()
            },
        );
        // Whoever has the old file open still reads the whole old text.
        let old = std::fs::File::open(&path).unwrap();
        let edit = PendingTextEdit {
            range: Range::new(Position::new(0, 4), Position::new(0, 7)),
            new_text: "new".into(),
        };
        let changes = BTreeMap::from([(path.clone(), vec![edit])]);
        let captures = HashMap::new();
        let mut replaced = ReplacedFiles::default();
        let done = apply_collected_changes(&changes, &captures, &ctx, &mut replaced).unwrap();
        assert!(done[0].warnings.is_empty(), "{:?}", done[0].warnings);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "let new = 1;\n");
        assert_eq!(std::io::read_to_string(&old).unwrap(), "let old = 1;\n");
        assert_ne!(
            old.metadata().unwrap().ino(),
            path.metadata().unwrap().ino()
        );
    }

    #[test]
    fn rename_large_workspace_edits_scan_source_once() {
        let row = "let café = \"🌍\";\r\n";
        let source = row.repeat(20_000);
        let edits = (19_000..20_000)
            .map(|line| PendingTextEdit {
                range: Range::new(Position::new(line, 4), Position::new(line, 8)),
                new_text: "renamed".into(),
            })
            .collect::<Vec<_>>();
        RENAME_SCAN_BYTES.with(|count| count.set(0));
        let actual = apply_text_edits(&source, &edits).unwrap();
        let expected = format!(
            "{}{}",
            row.repeat(19_000),
            "let renamed = \"🌍\";\r\n".repeat(1_000)
        );
        assert_eq!(actual, expected);
        let scanned = RENAME_SCAN_BYTES.with(|count| count.get());
        assert_eq!(scanned, 430_000, "indexed workspace edit scan bytes");
        eprintln!(
            "indexed workspace edit: {scanned} scan bytes for {} source bytes",
            source.len()
        );
        assert!(
            scanned <= source.len() * 2,
            "workspace edit scanned {scanned} bytes for {} source bytes",
            source.len()
        );
    }

    #[test]
    fn insertions_at_one_position_keep_their_order() {
        let edit = |start, end, text: &str| PendingTextEdit {
            range: Range::new(Position::new(0, start), Position::new(0, end)),
            new_text: text.into(),
        };
        for apply in [apply_text_edits, apply_text_edits_legacy] {
            let edits = [edit(0, 0, "A"), edit(0, 0, "B")];
            assert_eq!(apply("x", &edits).unwrap(), "ABx");
            let edits = [edit(0, 0, "A"), edit(0, 0, "B"), edit(0, 1, "C")];
            assert_eq!(apply("xy", &edits).unwrap(), "ABCy");
        }
    }

    #[test]
    fn rename_matches_sequential_utf16_boundary_and_overlap_semantics() {
        for source in ["", "a", "a\r\n🌍 café\r\n", "a\n\n", "🌍 café"] {
            let mut seed = 19u64;
            for _ in 0..512 {
                let mut edits = Vec::new();
                for _ in 0..4 {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let line = ((seed >> 32) % 4) as u32;
                    let start = ((seed >> 16) % 10) as u32;
                    let end = ((seed >> 8) % 10) as u32;
                    edits.push(PendingTextEdit {
                        range: Range::new(Position::new(line, start), Position::new(line, end)),
                        new_text: if seed % 2 == 0 { "new\n" } else { "" }.into(),
                    });
                }
                let actual = apply_text_edits(source, &edits).map_err(|error| error.to_string());
                let expected =
                    apply_text_edits_legacy(source, &edits).map_err(|error| error.to_string());
                assert_eq!(actual, expected, "source={source:?}, edits={edits:?}");
            }
        }
    }
}

fn utf16_column_to_byte(line: &str, character: u32) -> usize {
    let target = character as usize;
    let mut utf16_offset = 0;

    for (byte_offset, ch) in line.char_indices() {
        if utf16_offset >= target {
            return byte_offset;
        }

        let next = utf16_offset + ch.len_utf16();
        if next > target {
            return byte_offset;
        }

        utf16_offset = next;
    }

    line.len()
}

#[cfg(test)]
mod rollback_tests {
    use super::*;

    #[test]
    fn lsp_rename_reports_its_own_backup_skip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("source.ts");
        std::fs::write(&file, "const before = 1;\n").unwrap();
        let config = crate::config::Config {
            project_root: Some(root.clone()),
            storage_dir: Some(root.join("storage")),
            ..Default::default()
        };
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.backup().lock().set_policy(crate::backup::BackupPolicy {
            enabled: false,
            ..Default::default()
        });
        let uri = crate::lsp::position::uri_for_path(&file).unwrap();
        let edit = WorkspaceEdit {
            changes: Some(HashMap::from([(
                uri,
                vec![lsp_types::TextEdit {
                    range: Range::new(
                        lsp_types::Position::new(0, 6),
                        lsp_types::Position::new(0, 12),
                    ),
                    new_text: "after".into(),
                }],
            )])),
            ..Default::default()
        };
        let sent = SentTexts::from_disk_now();
        let result = apply_rename_response(&edit, &sent, &ctx, "rename-session", "rename");
        assert!(result.success, "{result:?}");
        assert_eq!(std::fs::read_to_string(file).unwrap(), "const after = 1;\n");
        assert_eq!(result.data["backup_skipped_reason"], "disabled");
    }

    /// Two files, each with an edit that renames `old` on its first line.
    fn two_files() -> (tempfile::TempDir, [PathBuf; 2], AppContext, WorkspaceEdit) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let files = ["a.ts", "b.ts"].map(|name| root.join(name));
        let mut changes = HashMap::new();
        for file in &files {
            std::fs::write(file, "old();\n").unwrap();
            changes.insert(
                crate::lsp::position::uri_for_path(file).unwrap(),
                vec![lsp_types::TextEdit {
                    range: Range::new(
                        lsp_types::Position::new(0, 0),
                        lsp_types::Position::new(0, 3),
                    ),
                    new_text: "new".into(),
                }],
            );
        }
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(root.join("storage")),
                ..Default::default()
            },
        );
        let edit = WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        };
        (dir, files, ctx, edit)
    }

    #[test]
    fn a_confined_rename_leaves_a_project_control_file_alone() {
        let (_dir, [first, _], ctx, mut edit) = two_files();
        let control = first.with_file_name(".vscode").join("tasks.ts");
        std::fs::create_dir(control.parent().unwrap()).unwrap();
        std::fs::write(&control, "old();\n").unwrap();
        let changes = edit.changes.as_mut().unwrap();
        let edits = changes.values().next().unwrap().clone();
        changes.insert(crate::lsp::position::uri_for_path(&control).unwrap(), edits);
        let sent = SentTexts::from_disk_now();

        let confined = ctx.force_restrict_guard("rename");
        let refused = apply_rename_response(&edit, &sent, &ctx, "rename-session", "rename");
        drop(confined);

        assert_eq!(
            refused.data["code"], "access_project_control",
            "{refused:?}"
        );
        for file in [&first, &control] {
            assert_eq!(std::fs::read_to_string(file).unwrap(), "old();\n");
        }
        let renamed = apply_rename_response(&edit, &sent, &ctx, "rename-session", "rename");
        assert!(renamed.success, "{renamed:?}");
        assert_eq!(std::fs::read_to_string(&control).unwrap(), "new();\n");
    }

    #[test]
    fn a_rename_refuses_a_file_saved_while_the_server_worked() {
        let (_dir, [first, second], ctx, edit) = two_files();
        let sent = SentTexts::from_disk_now();
        // Long enough for every file system to give the save a later time.
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&second, "log();\nold();\n").unwrap();

        let result = apply_rename_response(&edit, &sent, &ctx, "rename-session", "rename");

        assert_eq!(result.data["code"], "file_changed_since_read", "{result:?}");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "old();\n");
        assert_eq!(
            std::fs::read_to_string(&second).unwrap(),
            "log();\nold();\n"
        );
        assert!(ctx
            .backup()
            .lock()
            .preview_last_operation_paths("rename-session")
            .is_err());
    }

    #[test]
    fn a_refused_rename_saves_nothing_and_loses_no_older_entry() {
        let (_dir, files, ctx, edit) = two_files();
        let session = "rename-session";
        {
            let mut backup = ctx.backup().lock();
            backup.set_storage_dir(ctx.config().storage_dir.clone().unwrap());
            backup.set_temp_path_policy_for_tests(false);
            backup.set_policy(crate::backup::BackupPolicy {
                max_depth: 1,
                ..Default::default()
            });
            for file in &files {
                backup
                    .snapshot_with_op(session, file, "earlier edit", Some("earlier"))
                    .unwrap()
                    .unwrap();
            }
            backup.record_post_mutation_states();
        }
        let checkpoints: std::collections::BTreeSet<String> =
            (0..20).map(|index| format!("named-{index}")).collect();
        for name in &checkpoints {
            ctx.checkpoint()
                .lock()
                .create_for_files(session, name, files.to_vec())
                .unwrap();
        }
        let steps = |ctx: &AppContext| {
            let backup = ctx.backup().lock();
            files.each_ref().map(|file| {
                backup
                    .try_history(session, file)
                    .unwrap()
                    .into_iter()
                    .map(|entry| entry.backup_id)
                    .collect::<Vec<_>>()
            })
        };
        let steps_before = steps(&ctx);
        assert!(steps_before.iter().all(|steps| steps.len() == 1));
        let sent = SentTexts::from_disk_now();
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&files[1], "log();\nold();\n").unwrap();
        let used_before = ctx.backup().lock().disk_io_count_for_tests();

        let result = apply_rename_response(&edit, &sent, &ctx, session, "rename");

        assert_eq!(result.data["code"], "file_changed_since_read", "{result:?}");
        assert_eq!(
            ctx.backup().lock().disk_io_count_for_tests(),
            used_before,
            "the undo history was not opened"
        );
        assert_eq!(steps(&ctx), steps_before);
        let kept: std::collections::BTreeSet<String> = ctx
            .checkpoint()
            .lock()
            .list(session)
            .unwrap()
            .into_iter()
            .map(|checkpoint| checkpoint.name)
            .collect();
        assert_eq!(kept, checkpoints);
    }

    #[test]
    fn a_rename_keeps_a_save_that_lands_just_before_its_write() {
        let (_dir, [first, second], ctx, edit) = two_files();
        let sent = SentTexts::from_disk_now();
        let saved = second.clone();
        mutation::set_before_check(
            &second,
            Some(std::sync::Arc::new(move || {
                std::fs::write(&saved, "log();\nold();\n").unwrap();
            })),
        );

        let result = apply_rename_response(&edit, &sent, &ctx, "rename-session", "rename");
        mutation::set_before_check(&second, None);

        assert!(!result.success, "{result:?}");
        assert_eq!(result.data["rollback_complete"], true, "{result:?}");
        // The first file was already renamed, and is put back.
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "old();\n");
        assert_eq!(
            std::fs::read_to_string(&second).unwrap(),
            "log();\nold();\n"
        );
    }

    #[test]
    fn history_off_rename_rolls_back_without_a_recovery_checkpoint() {
        for save_both in [false, true] {
            let (_dir, [first, second], ctx, edit) = two_files();
            ctx.backup().lock().set_policy(crate::backup::BackupPolicy {
                enabled: false,
                ..Default::default()
            });
            let sent = SentTexts::from_disk_now();
            let saved = [first.clone(), second.clone()];
            mutation::set_before_check(
                &second,
                Some(std::sync::Arc::new(move || {
                    std::fs::write(&saved[1], "saved();\n").unwrap();
                    if save_both {
                        std::fs::write(&saved[0], "saved();\n").unwrap();
                    }
                })),
            );

            let result = apply_rename_response(&edit, &sent, &ctx, "rename-session", "rename");
            mutation::set_before_check(&second, None);

            assert!(!result.success, "{result:?}");
            assert_eq!(result.data["rollback_complete"], !save_both, "{result:?}");
            assert!(result.data.get("recovery_checkpoint").is_none());
            assert_eq!(std::fs::read_to_string(second).unwrap(), "saved();\n");
            assert_eq!(
                std::fs::read_to_string(first).unwrap(),
                if save_both { "saved();\n" } else { "old();\n" }
            );
        }
    }

    /// "Save All" in an editor saves a file that the rename already changed,
    /// together with the one it is about to change.
    #[test]
    fn a_rename_rollback_keeps_a_save_of_every_file() {
        let (_dir, [first, second], ctx, edit) = two_files();
        let sent = SentTexts::from_disk_now();
        let saved = [first.clone(), second.clone()];
        mutation::set_before_check(
            &second,
            Some(std::sync::Arc::new(move || {
                for path in &saved {
                    std::fs::write(path, "saved();\n").unwrap();
                }
            })),
        );

        let result = apply_rename_response(&edit, &sent, &ctx, "rename-session", "rename");
        mutation::set_before_check(&second, None);

        assert_eq!(std::fs::read_to_string(&first).unwrap(), "saved();\n");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "saved();\n");
        assert_eq!(result.data["rollback_complete"], false, "{result:?}");
        let left = result.data["rollback_error"].as_str().unwrap();
        assert!(
            left.ends_with("a.ts: it no longer holds what AFT wrote, so it was left as it is"),
            "{left}"
        );
        // The old text is still in the checkpoint and in undo, for this file only.
        let undoable = ctx
            .backup()
            .lock()
            .preview_last_operation_paths("rename-session")
            .unwrap();
        assert_eq!(undoable.len(), 1, "{undoable:?}");
        assert!(undoable[0].ends_with("a.ts"), "{undoable:?}");
        let checkpoint = result.data["recovery_checkpoint"].as_str().unwrap();
        ctx.checkpoint()
            .lock()
            .restore("rename-session", checkpoint)
            .unwrap();
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "old();\n");
    }

    /// Replace the fixture's file as a rename does.
    fn replace(file: &Path) -> ReplacedFiles<'static> {
        let mut replaced = ReplacedFiles::default();
        let seen = mutation::Version::read(file);
        replaced
            .replace(file, &b"before"[..], b"after", &seen)
            .unwrap();
        replaced
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, AppContext, RenameRollback) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("source.ts");
        std::fs::write(&file, "before").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        );
        let changes = BTreeMap::from([(file.clone(), Vec::new())]);
        let captures = capture_affected_files(&changes).unwrap();
        let rollback = snapshot_affected_files(
            &changes,
            captures,
            "rename-recovery",
            &ctx,
            "rename-operation",
        )
        .unwrap();
        (dir, file, ctx, rollback)
    }

    #[test]
    fn rename_restore_failure_is_reported_and_recovery_is_retained() {
        let (_dir, file, ctx, rollback) = fixture();
        let replaced = replace(&file);
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let outcome = rollback_rename(&ctx, "rename-recovery", &rollback, replaced);
        let response = rename_failure_response(
            "rename",
            &LspError::NotFound("apply failed".into()),
            rollback.checkpoint_name.as_deref(),
            &outcome,
        );
        assert_eq!(response.data["rollback_complete"], false);
        assert!(response.data["rollback_error"]
            .as_str()
            .is_some_and(|message| !message.is_empty()));
        assert!(response.data["message"]
            .as_str()
            .unwrap()
            .contains("rollback incomplete"));
        assert_eq!(
            response.data["recovery_checkpoint"],
            rollback.checkpoint_name.as_deref().unwrap()
        );
        let retained = ctx
            .backup()
            .lock()
            .preview_last_operation_paths("rename-recovery")
            .unwrap();
        assert_eq!(retained.len(), 1);
        assert_eq!(
            std::fs::canonicalize(&retained[0]).unwrap(),
            std::fs::canonicalize(&file).unwrap()
        );
        std::fs::remove_dir(&file).unwrap();
        ctx.checkpoint()
            .lock()
            .restore(
                "rename-recovery",
                rollback.checkpoint_name.as_deref().unwrap(),
            )
            .unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), "before");
    }

    #[test]
    fn complete_rename_rollback_preserves_error_text_and_discards_backups() {
        let (_dir, file, ctx, rollback) = fixture();
        let replaced = replace(&file);
        let outcome = rollback_rename(&ctx, "rename-recovery", &rollback, replaced);
        let error = LspError::NotFound("apply failed".into());
        let response = rename_failure_response(
            "rename",
            &error,
            rollback.checkpoint_name.as_deref(),
            &outcome,
        );
        assert_eq!(response.data["rollback_complete"], true);
        assert!(response.data.get("rollback_error").is_none());
        assert_eq!(response.data["message"], format!("rename failed: {error}"));
        assert_eq!(std::fs::read_to_string(file).unwrap(), "before");
        assert!(ctx
            .backup()
            .lock()
            .preview_last_operation_paths("rename-recovery")
            .is_err());
    }
}
