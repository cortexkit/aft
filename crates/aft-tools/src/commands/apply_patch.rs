//! Rust implementation of the `apply_patch` command.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use aft_base::held_entry::HeldEntry;
use aft_store::ContentKey;
use lsp_types::FileChangeType;
use serde_json::{json, Value};

use super::content_target::{language_link, validate_content_path};
use super::patch_diagnostics;
use crate::context::{edit_diagnostics::PostWriteFile, AppContext};
use crate::edit;
use crate::edit::guarded::{remove_seen, ReplaceError, ReplacedFiles, NOT_OURS};
use crate::error::AftError;
use crate::patch::apply::apply_update_chunks_reporting;
use crate::patch::parser::{parse_patch, Hunk};
use crate::protocol::{RawRequest, Response};

#[derive(Clone)]
struct ResolvedHunk {
    hunk: Hunk,
    source: ResolvedPath,
    move_dest: Option<ResolvedPath>,
}

#[derive(Clone)]
struct ResolvedPath {
    abs: PathBuf,
    written: PathBuf,
    rel: String,
    /// See [`language_link`].
    language_link: Option<PathBuf>,
}

#[derive(Default)]
struct PatchAdmission {
    locks: std::cell::RefCell<HashMap<PathBuf, edit::mutation::FileLock>>,
    installed: std::cell::RefCell<HashMap<PathBuf, Option<ContentKey>>>,
    case_aliases: std::cell::RefCell<HashMap<PathBuf, PathBuf>>,
    document_authors: std::cell::RefCell<HashMap<PathBuf, super::document_author::PendingAuthor>>,
    last: HashMap<PathBuf, usize>,
    last_removal: HashMap<PathBuf, usize>,
    index: std::cell::Cell<usize>,
}

impl PatchAdmission {
    fn acquire(req: &RawRequest, resolved: &[ResolvedHunk]) -> Result<Self, Response> {
        let mut last = HashMap::new();
        let mut last_removal = HashMap::new();
        for (index, hunk) in resolved.iter().enumerate() {
            last.insert(hunk.source.abs.clone(), index);
            if matches!(hunk.hunk, Hunk::Delete { .. }) || hunk.move_dest.is_some() {
                last_removal.insert(hunk.source.abs.clone(), index);
            }
            if let Some(dest) = &hunk.move_dest {
                last.insert(dest.abs.clone(), index);
            }
        }
        let mut paths: Vec<_> = last.keys().cloned().collect();
        paths.sort();
        let versions: Vec<_> = paths
            .iter()
            .map(|path| {
                if !super::edit_approval::active()
                    && aft_documents::Format::from_name(path).is_some()
                    && path.exists()
                {
                    // The document path will compare the exact bounded input
                    // it opened for this hunk, before saving a byte snapshot.
                    edit::mutation::Version::without_content(path)
                } else {
                    // A personal preview includes the package bytes. Use the
                    // same version here so format-only saves invalidate it too.
                    edit::mutation::Version::read(path)
                }
            })
            .collect();
        for path in &paths {
            edit::mutation::before_check(path);
        }
        let refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
        let locks = edit::mutation::lock_files(&refs);
        super::edit_approval::versions(&req.id, refs.iter().copied().zip(&versions))?;
        for (path, version) in paths.iter().zip(versions) {
            if let Err(error) = version.check(path) {
                // No hunk has run yet. A change while acquiring the locks
                // invalidates the displayed preview just like an earlier one.
                return Err(if super::edit_approval::active() {
                    super::edit_approval::stale(&req.id)
                } else {
                    Response::error(&req.id, error.code(), error.to_string())
                });
            }
        }
        Ok(Self {
            locks: std::cell::RefCell::new(paths.into_iter().zip(locks).collect()),
            installed: Default::default(),
            case_aliases: Default::default(),
            document_authors: Default::default(),
            last,
            last_removal,
            index: std::cell::Cell::new(0),
        })
    }

    fn may_remove_later(&self, path: &Path) -> bool {
        self.last_removal
            .get(path)
            .is_some_and(|&index| index > self.index.get())
    }

    fn written(&self, path: &Path) {
        if self.last.get(path) == Some(&self.index.get()) {
            self.locks.borrow_mut().remove(path);
        }
    }

    fn installed(&self, path: &Path, bytes: Option<&[u8]>) {
        // A post-write disk read may already see another program's save.
        let aliases = self.case_aliases.borrow();
        let key = aliases.get(path).map_or(path, PathBuf::as_path);
        self.installed
            .borrow_mut()
            .insert(key.to_path_buf(), bytes.map(ContentKey::of));
    }

    fn expected(&self, path: &Path) -> Option<Option<ContentKey>> {
        let aliases = self.case_aliases.borrow();
        let key = aliases.get(path).map_or(path, PathBuf::as_path);
        self.installed.borrow().get(key).cloned()
    }

    fn remember_case_alias(&self, source: &Path, dest: &Path) {
        let mut aliases = self.case_aliases.borrow_mut();
        let key = aliases
            .get(source)
            .map_or(source, PathBuf::as_path)
            .to_path_buf();
        if dest != key {
            aliases.insert(dest.to_path_buf(), key);
        }
    }

    fn conflict(file: &ResolvedPath) -> String {
        format!(
            "{} was changed by another program after this patch's earlier change to it, so this part wasn't applied. Read the file again.",
            file.rel,
        )
    }

    fn check_bytes(&self, file: &ResolvedPath, bytes: &[u8]) -> Result<(), String> {
        if self
            .expected(&file.abs)
            .is_some_and(|expected| expected != Some(ContentKey::of(bytes)))
        {
            return Err(Self::conflict(file));
        }
        Ok(())
    }

    fn check_presence(&self, file: &ResolvedPath) -> Result<(), String> {
        if let Some(expected) = self.expected(&file.abs) {
            let missing = fs::symlink_metadata(&file.abs)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            if expected.is_none() != missing {
                return Err(Self::conflict(file));
            }
        }
        Ok(())
    }

    /// Add and move destinations normally must be absent and are not opened for editing.
    fn check_destination(&self, file: &ResolvedPath) -> Result<(), String> {
        self.check_presence(file)?;
        if self
            .expected(&file.abs)
            .is_some_and(|expected| expected.is_some())
        {
            let bytes =
                edit::mutation::read_regular(&file.abs).map_err(|_| Self::conflict(file))?;
            self.check_bytes(file, &bytes)?;
        }
        Ok(())
    }

    fn finish_hunk(&self) {
        self.locks
            .borrow_mut()
            .retain(|path, _| self.last[path] != self.index.get());
    }
}

struct AppliedHunkResult {
    index: usize,
    kind: &'static str,
    file_path: PathBuf,
    display_path: PathBuf,
    move_path: Option<PathBuf>,
    before: String,
    after: String,
    delete_lines: Option<usize>,
    rollback_skipped_reason: Option<&'static str>,
    /// Reply lines about hunks that matched only loosely.
    loose_match_notices: Vec<String>,
    /// Why the file was not formatted. After "file_changed" or "file_deleted",
    /// `after` is what someone else left: their version, or nothing.
    format_skipped_reason: Option<String>,
    document: Option<Value>,
}

struct DiffEntry<'a> {
    file_path: PathBuf,
    display_path: PathBuf,
    move_path: Option<PathBuf>,
    last_kind: &'static str,
    before: &'a str,
    after: &'a str,
    delete_lines: Option<usize>,
    hunk_count: usize,
    syntax_error_line: Option<usize>,
    syntax_skipped_reason: Option<&'static str>,
    rollback_skipped_reason: Option<&'static str>,
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Agent-facing DISPLAY paths (relativePath, movePath, diff headers) are
/// forward-slash normalized so they are stable across platforms — matching the
/// rest of AFT's tools (e.g. outline's `path_to_slash`). Without this, Windows
/// emits `nested\dest.txt` and breaks the cross-platform display contract.
fn display_slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn command_params(req: &RawRequest) -> &Value {
    req.params
        .get("params")
        .filter(|params| params.is_object())
        .unwrap_or(&req.params)
}

fn project_root(ctx: &AppContext) -> Option<PathBuf> {
    ctx.config().project_root.clone()
}

fn project_root_for_relative_paths(ctx: &AppContext) -> Option<PathBuf> {
    project_root(ctx)
}

fn resolve_patch_input(ctx: &AppContext, path: &str) -> PathBuf {
    let raw = Path::new(path);
    if raw.is_absolute() {
        raw.to_path_buf()
    } else if let Some(root) = project_root(ctx) {
        root.join(raw)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(raw)
    }
}

fn normalize_resolved_path(path: PathBuf) -> PathBuf {
    crate::path_identity::canonicalize_normalized(&path)
}

fn normalize_write_location(path: PathBuf) -> PathBuf {
    let normalized = crate::path_identity::normalize_path(&path);
    let Some(file_name) = normalized.file_name() else {
        return normalize_resolved_path(normalized);
    };
    let parent = normalized.parent().unwrap_or_else(|| Path::new(""));
    let parent = normalize_resolved_path(parent.to_path_buf());
    crate::path_identity::normalize_path(&parent.join(file_name))
}

fn relative_path(abs: &Path, root: Option<&Path>) -> String {
    let abs = crate::path_identity::canonicalize_normalized(abs);
    if let Some(root) = root {
        // Bare canonical paths are verbatim (`\\?\`) on Windows, while a
        // configured root can already be non-verbatim. Normalize both sides
        // before `strip_prefix` so patch responses stay project-relative.
        let root = crate::path_identity::canonicalize_normalized(root);
        if let Ok(rel) = abs.strip_prefix(&root) {
            return display_slash(rel);
        }
        // A deleted or moved-away file cannot be canonicalized. Resolve its
        // nearest existing ancestor so an aliased root still compares equal,
        // without changing the operation's filePath or the absolute fallback.
        for ancestor in abs.ancestors().skip(1) {
            if let Ok(canonical) = fs::canonicalize(ancestor) {
                let comparison = crate::path_identity::normalize_path(
                    &canonical.join(abs.strip_prefix(ancestor).unwrap()),
                );
                if let Ok(rel) = comparison.strip_prefix(&root) {
                    return display_slash(rel);
                }
                break;
            }
        }
    }
    display_slash(&abs)
}

fn resolve_path(
    req: &RawRequest,
    ctx: &AppContext,
    path: &str,
    preserve_final_component: bool,
) -> Result<ResolvedPath, Response> {
    // Checked on the raw spelling: once joined onto the project root below,
    // `issue://7` no longer looks like a GitHub address.
    crate::commands::github_comments::reject_github_resource_path(
        &req.id,
        req.host_tool_names().patch(),
        path,
    )?;
    let input = resolve_patch_input(ctx, path);
    let validated = if preserve_final_component {
        // Deleting a file or moving it away always needs the usual permission.
        let _usual = aft_base::settings_approval::usual_permission();
        ctx.validate_write_location(&req.id, &input)?
    } else {
        validate_content_path(ctx, &req.id, &input)?
    };
    let abs = if preserve_final_component {
        normalize_write_location(validated)
    } else {
        normalize_resolved_path(validated)
    };
    // A path that stands for the entry itself never leads through a link.
    let language_link = (!preserve_final_component)
        .then(|| language_link(ctx, &input, &abs))
        .flatten();
    let root = project_root_for_relative_paths(ctx);
    let rel = if preserve_final_component {
        relative_path_without_final_resolution(&abs, root.as_deref())
    } else {
        relative_path(&abs, root.as_deref())
    };
    Ok(ResolvedPath {
        abs,
        written: input,
        rel,
        language_link,
    })
}

fn relative_path_without_final_resolution(abs: &Path, root: Option<&Path>) -> String {
    if let Some(root) = root {
        let root = crate::path_identity::canonicalize_normalized(root);
        if let Ok(rel) = abs.strip_prefix(root) {
            return display_slash(rel);
        }
    }
    display_slash(abs)
}

fn reject_symlink_delete(
    req: &RawRequest,
    path: &str,
    resolved: &ResolvedPath,
) -> Result<(), Response> {
    reject_symlink_leaf(req, "delete symlink", path, resolved)
}

/// A move writes its new content through a destination symlink into the
/// link's target, while the access check and the undo snapshot cover only
/// the link itself: the target could lie outside the project root, and undo
/// would recreate the link without restoring the target's old content.
fn reject_symlink_move_destination(
    req: &RawRequest,
    path: &str,
    resolved: &ResolvedPath,
) -> Result<(), Response> {
    reject_symlink_leaf(req, "move onto symlink", path, resolved)
}

/// Refuse `action` when the final component of `resolved` is a symlink.
fn reject_symlink_leaf(
    req: &RawRequest,
    action: &str,
    path: &str,
    resolved: &ResolvedPath,
) -> Result<(), Response> {
    let names = req.host_tool_names();
    let tool = names.patch();
    let metadata = match fs::symlink_metadata(&resolved.abs) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(Response::error(
                &req.id,
                "io_error",
                format!("{tool}: failed to inspect '{path}': {error}"),
            ));
        }
    };

    if metadata.file_type().is_symlink() {
        return Err(Response::error(
            &req.id,
            "invalid_request",
            format!("{tool}: refusing to {action} '{path}'; symlink undo is not supported"),
        ));
    }

    Ok(())
}

fn is_symlink_leaf(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

fn remember_path(
    abs: &Path,
    rel: &str,
    affected_abs: &mut Vec<String>,
    affected_rel: &mut Vec<String>,
) {
    let abs_s = path_string(abs);
    if !affected_abs.iter().any(|existing| existing == &abs_s) {
        affected_abs.push(abs_s);
    }
    if !affected_rel.iter().any(|existing| existing == rel) {
        affected_rel.push(rel.to_string());
    }
}

fn resolve_hunks(
    req: &RawRequest,
    ctx: &AppContext,
    hunks: Vec<Hunk>,
) -> Result<(Vec<ResolvedHunk>, Vec<String>, Vec<String>), Response> {
    let mut resolved = Vec::with_capacity(hunks.len());
    let mut affected_abs = Vec::new();
    let mut affected_rel = Vec::new();

    for hunk in hunks {
        let (source_path, move_path, preserve_source_entry) = match &hunk {
            Hunk::Add { path, .. } => (path.as_str(), None, false),
            Hunk::Delete { path } => (path.as_str(), None, true),
            Hunk::Update {
                path, move_path, ..
            } => (path.as_str(), move_path.as_deref(), move_path.is_some()),
        };
        let source = resolve_path(req, ctx, source_path, preserve_source_entry)?;
        if matches!(&hunk, Hunk::Delete { .. }) {
            reject_symlink_delete(req, source_path, &source)?;
        }
        if move_path.is_some() && is_symlink_leaf(&source.abs) {
            // A move keeps the source's own entry so it can remove a link
            // rather than its target, but it still reads the content through
            // the link: authorize that target exactly as a direct read would.
            resolve_path(req, ctx, source_path, false)?;
        }
        remember_path(
            &source.abs,
            &source.rel,
            &mut affected_abs,
            &mut affected_rel,
        );
        let move_dest = if let Some(move_path) = move_path {
            let dest = resolve_path(req, ctx, move_path, true)?;
            // Checked before the same-file case too: a move back onto the
            // same symlink would otherwise become an in-place update through
            // a link whose target was never authorized.
            reject_symlink_move_destination(req, move_path, &dest)?;
            if dest.abs == source.abs {
                // Models can spell an in-place edit as a move back to the same file.
                // Drop the move so apply and preview both use the normal update path.
                None
            } else {
                remember_path(&dest.abs, &dest.rel, &mut affected_abs, &mut affected_rel);
                Some(dest)
            }
        } else {
            None
        };
        resolved.push(ResolvedHunk {
            hunk,
            source,
            move_dest,
        });
    }

    Ok((resolved, affected_abs, affected_rel))
}

fn occupied_move_message(hunk: &ResolvedHunk, dest: &ResolvedPath) -> String {
    let (source, destination) = match &hunk.hunk {
        Hunk::Update {
            path,
            move_path: Some(move_path),
            ..
        } => (path.as_str(), move_path.as_str()),
        _ => (hunk.source.rel.as_str(), dest.rel.as_str()),
    };
    format!("Failed to move {source} to {destination}: file already exists. Nothing was changed; use *** Delete File: first if you mean to replace it.")
}

fn validate_move_destinations(resolved: &[ResolvedHunk]) -> Result<(), String> {
    let mut virtual_exists = HashMap::new();
    for hunk in resolved {
        let source_key = normalize_resolved_path(hunk.source.abs.clone());
        match &hunk.hunk {
            Hunk::Add { .. } => {
                virtual_exists.insert(source_key, true);
            }
            Hunk::Delete { .. } => {
                virtual_exists.insert(source_key, false);
            }
            Hunk::Update { .. } => {
                let Some(dest) = &hunk.move_dest else {
                    continue;
                };
                let dest_key = normalize_resolved_path(dest.abs.clone());
                let occupied = virtual_exists.get(&dest_key).copied().unwrap_or_else(|| {
                    !fs::symlink_metadata(&dest.abs)
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                });
                if occupied && !edit::case_rename::is_case_only_alias(&hunk.source.abs, &dest.abs) {
                    if source_key == dest_key && !is_symlink_leaf(&hunk.source.abs) {
                        return Err("move: source and destination are the same file".into());
                    }
                    return Err(occupied_move_message(hunk, dest));
                }
                virtual_exists.insert(source_key, false);
                virtual_exists.insert(dest_key, true);
            }
        }
    }
    Ok(())
}

fn line_count(content: &str) -> usize {
    if content.is_empty() {
        return 0;
    }
    let mut parts = content.split('\n').collect::<Vec<_>>();
    if parts.last() == Some(&"") {
        parts.pop();
    }
    parts.len()
}

fn ensure_parent_dirs(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            HeldEntry::create_folders_above(path)
                .map_err(|error| format!("failed to create directories: {error}"))?;
        }
    }
    Ok(())
}

fn discard_latest_backup(ctx: &AppContext, req: &RawRequest, op_id: &str, path: &Path) {
    ctx.backup()
        .lock()
        .discard_latest_operation_entry_for_path(req.session(), op_id, path);
}

fn snapshot_for_write_once(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    op_id: &str,
    existed: bool,
    moved_from: Option<&Path>,
    description: &str,
    backed_paths: &mut HashSet<PathBuf>,
) -> Result<bool, String> {
    if backed_paths.contains(path) {
        if let Some(source) = moved_from {
            ctx.backup()
                .lock()
                .mark_move_destination(req.session(), op_id, path, source)
                .map_err(|error| error.to_string())?;
        }
        return Ok(false);
    }

    if existed {
        edit::auto_backup(ctx, req.session(), path, description, Some(op_id))
            .map(|_| ())
            .map_err(|error| error.to_string())
    } else {
        let mut backup = ctx.backup().lock();
        match moved_from {
            Some(source) => {
                backup.snapshot_move_destination(req.session(), op_id, path, source, description)
            }
            None => backup.snapshot_op_tombstone(req.session(), op_id, path, description),
        }
        .map(|_| ())
        .map_err(|error| error.to_string())
    }?;
    backed_paths.insert(path.to_path_buf());
    Ok(true)
}

/// What a patched text is written over.
#[derive(Clone, Copy)]
enum PatchTarget<'a> {
    /// Nothing: the patch adds the file.
    Absent,
    /// The file whose text the patch was applied to, as it was read.
    Read(&'a str, &'a edit::EditObservation),
    /// Nothing: the patch moves the file here from this path.
    MovedFrom(&'a Path),
}

fn write_patched_file(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    req: &RawRequest,
    ctx: &AppContext,
    file: &ResolvedPath,
    content: &str,
    op_id: &str,
    description: &str,
    backed_paths: &mut HashSet<PathBuf>,
    created_in_call: bool,
    write_warnings: &mut Vec<String>,
    admission: &PatchAdmission,
    target: PatchTarget<'_>,
) -> Result<PatchedFile, String> {
    let path = file.abs.as_path();
    if let PatchTarget::Read(_, observation) = target {
        observation.check(path).map_err(|error| error.to_string())?;
    }
    let (original, moved_from) = match target {
        PatchTarget::Absent => (None, None),
        PatchTarget::Read(original, _) => (Some(original), None),
        PatchTarget::MovedFrom(source) => (None, Some(source)),
    };
    let existed = original.is_some();

    let snapshot_taken = crate::backup::with_expected_content(content.as_bytes(), || {
        snapshot_for_write_once(
            req,
            ctx,
            path,
            op_id,
            existed,
            moved_from,
            description,
            backed_paths,
        )
    })?;
    if let Err(error) = ensure_parent_dirs(path) {
        if snapshot_taken {
            discard_latest_backup(ctx, req, op_id, path);
            backed_paths.remove(path);
        }
        return Err(error);
    }
    if !snapshot_taken {
        // An earlier hunk saved this path's undo step for its own content.
        ctx.backup()
            .lock()
            .expect_content_in_step(req.session(), op_id, path, content.as_bytes());
    }

    let params = command_params(req);
    // A file this patch created has nothing from before the call to protect:
    // it is never rolled back, and its final content is syntax-checked once
    // after every hunk has run (see `created_file_syntax_checks`).
    let config = ctx.config();
    let write_over = |seen: &edit::mutation::Version| {
        edit::write_format_validate_admitted(
            tool_policy,
            path,
            content,
            seen,
            edit::WriteConfig::for_target(&config).with_language_of(file.language_link.as_deref()),
            params,
            created_in_call,
            &|| admission.written(path),
        )
    };
    let written = match target {
        PatchTarget::MovedFrom(source) => edit::create_format_validate_admitted(
            tool_policy,
            path,
            content,
            edit::WriteConfig::for_target(&config),
            params,
            created_in_call,
            source,
            &|| admission.written(path),
        ),
        PatchTarget::Read(_, observation) => write_over(observation.seen()),
        PatchTarget::Absent => write_over(&edit::mutation::Version::missing(path)),
    };
    let mut write_result = match written {
        Ok(result) => result,
        Err(error) => {
            // A write that fails leaves the old text there or puts it back
            // itself. Only when taking back broken syntax fails does the file
            // still hold the patched text. A write that was refused because
            // someone else saved the file has nothing to put back.
            let mut patched = ReplacedFiles::default();
            let refused = matches!(error, AftError::FileChangedSinceRead { .. });
            if let Some(original) = original.filter(|_| !refused) {
                let original = Some(Cow::Borrowed(original.as_bytes()));
                patched.note(path, original, content.as_bytes());
            }
            // If the old text isn't back, its undo step stays.
            if let Some((_, reason)) = patched.restore(|_, _| {}).pop() {
                return Err(if reason == NOT_OURS {
                    format!("{error}; the file holds neither its old text nor the patched one now, so it was left as it is")
                } else {
                    format!("{error}; its old text could not be put back: {reason}")
                });
            }
            if snapshot_taken {
                discard_latest_backup(ctx, req, op_id, path);
                backed_paths.remove(path);
            }
            return Err(error.to_string());
        }
    };

    // Warnings from both the write and a syntax rollback reach the reply even
    // when the hunk fails, so a recovery copy or lost mode is never hidden.
    write_warnings.append(&mut write_result.write_warnings);
    if write_result.rolled_back {
        if snapshot_taken {
            discard_latest_backup(ctx, req, op_id, path);
            backed_paths.remove(path);
        }
        return Err("produced invalid syntax (rolled back)".to_string());
    }

    admission.installed(path, Some(write_result.text_left(content).as_bytes()));
    let on_disk = edit::mutation::read_regular_text(path).ok();
    let deleted = on_disk.is_none() && write_result.deleted_before_format();
    let final_content =
        on_disk.unwrap_or_else(|| write_result.text_if_unreadable(content).to_string());
    let change_type = if existed {
        FileChangeType::CHANGED
    } else {
        FileChangeType::CREATED
    };
    // Opening a deleted file in the language server would bring its text back
    // there, so leave that file out.
    if !deleted {
        ctx.lsp_notify_watched_config_file(path, change_type);
        let edited = PostWriteFile::new(path, file.language_link.as_deref(), path);
        if !patch_diagnostics::wants_diagnostics(params) {
            let _ = ctx.lsp_post_write(edited, &final_content, params);
        } else if admission.may_remove_later(path) {
            // A later hunk could delete or move this path. Send its write while
            // the file is still present, just as a patch without diagnostics does.
            let mut notify_params = params.clone();
            notify_params["diagnostics"] = Value::Bool(false);
            let _ = ctx.lsp_post_write(edited, &final_content, &notify_params);
        } else {
            ctx.add_pending_tier2_paths([path.to_path_buf()]);
        }
    }
    let mut created = ReplacedFiles::default();
    if moved_from.is_some() {
        created.note(path, None, write_result.text_left(content).as_bytes());
    }
    Ok(PatchedFile {
        final_content,
        created,
        snapshot_taken,
        rollback_skipped_reason: write_result.rollback_skipped_reason(),
        format_skipped_reason: write_result.format_skipped_reason,
    })
}

struct PatchedFile {
    final_content: String,
    /// The new file of a move, which a failure in a later step takes back.
    created: ReplacedFiles<'static>,
    snapshot_taken: bool,
    rollback_skipped_reason: Option<&'static str>,
    format_skipped_reason: Option<String>,
}

struct UpdateFailure {
    message: String,
    rollback_skipped_reason: Option<&'static str>,
    refusal: Option<Value>,
}

impl UpdateFailure {
    fn not_text(error: &AftError) -> Self {
        Self {
            message: match error {
                AftError::InvalidRequest { message } => message.clone(),
                _ => error.to_string(),
            },
            rollback_skipped_reason: None,
            refusal: Some(error.to_error_json()),
        }
    }

    fn into_report(self, path: &str) -> Value {
        let mut failure = json!({ "path": path, "error": self.message });
        if let Some(reason) = self.rollback_skipped_reason {
            failure["rollback_skipped_reason"] = json!(reason);
        }
        if let Some(detail) = self.refusal {
            failure["code"] = detail["code"].clone();
            if let Some(kind) = detail.get("kind") {
                failure["kind"] = kind.clone();
            }
        }
        failure
    }
}

impl From<String> for UpdateFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            rollback_skipped_reason: None,
            refusal: None,
        }
    }
}

fn delete_file_with_backup(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    op_id: &str,
    backed_paths: &mut HashSet<PathBuf>,
    seen: &edit::mutation::Version,
) -> Result<bool, String> {
    let snapshot_taken = if backed_paths.contains(path) {
        false
    } else {
        edit::auto_backup(
            ctx,
            req.session(),
            path,
            &format!("{}: pre-delete backup", req.host_tool_names().patch()),
            Some(op_id),
        )
        .map_err(|error| error.to_string())?;
        backed_paths.insert(path.to_path_buf());
        true
    };

    if let Err(error) = edit::guarded::remove_seen(path, seen) {
        if snapshot_taken {
            discard_latest_backup(ctx, req, op_id, path);
            backed_paths.remove(path);
        }
        return Err(match error {
            edit::guarded::ReplaceError::Changed(error) => error.to_string(),
            edit::guarded::ReplaceError::Failed(error) => format!("failed to delete: {error}"),
        });
    }
    ctx.lsp_notify_watched_config_file(path, FileChangeType::DELETED);
    Ok(snapshot_taken)
}

fn read_required(path: &Path, action: &str, patch_path: &str) -> Result<String, String> {
    edit::mutation::read_regular_text(path)
        .map_err(|error| format!("Failed to {action} {patch_path}: {error}"))
}

fn preview_virtual_content(
    virtual_files: &HashMap<PathBuf, Option<String>>,
    path: &Path,
) -> Option<Option<String>> {
    virtual_files.get(path).cloned()
}

fn read_preview_content(
    virtual_files: &HashMap<PathBuf, Option<String>>,
    path: &Path,
    action: &str,
    patch_path: &str,
) -> Result<String, String> {
    if let Some(content) = preview_virtual_content(virtual_files, path) {
        return content.ok_or_else(|| {
            format!(
                "Failed to {action} {patch_path}: file not found: {}",
                path_string(path)
            )
        });
    }
    read_required(path, action, patch_path)
}

fn build_preview_response(
    req: &RawRequest,
    ctx: &AppContext,
    resolved: &[ResolvedHunk],
    affected_abs: Vec<String>,
    affected_rel: Vec<String>,
) -> Response {
    use super::edit_target;

    let mut virtual_files: HashMap<PathBuf, Option<String>> = HashMap::new();
    let permission_files = super::edit_approval::active().then(|| {
        resolved
            .iter()
            .flat_map(|hunk| {
                std::iter::once(hunk.source.abs.as_path())
                    .chain(hunk.move_dest.iter().map(|dest| dest.abs.as_path()))
            })
            .map(|path| (path, edit::mutation::Version::read(path)))
            .collect::<std::collections::BTreeMap<_, _>>()
    });
    let mut virtual_documents = HashMap::<PathBuf, edit_target::Document>::new();
    let mut document_files = Vec::new();
    let mut patches = Vec::new();
    let mut budget = edit::DiffBudget::new(1);
    let mut question_diff =
        super::edit_approval::previewing().then(super::edit_approval::QuestionDiff::default);
    let mut render = |file: &str, before: &str, after: &str| {
        if let Some(diff) = &mut question_diff {
            diff.text(file, file, file, before, after);
        } else {
            patches.push(budget.render(file, before, after));
        }
    };
    let filepath = affected_rel
        .first()
        .cloned()
        .unwrap_or_else(|| ".".to_string());

    for resolved_hunk in resolved {
        match &resolved_hunk.hunk {
            Hunk::Add { path, contents } => {
                let virtual_content =
                    preview_virtual_content(&virtual_files, &resolved_hunk.source.abs);
                let exists = virtual_content
                    .as_ref()
                    .map(Option::is_some)
                    .unwrap_or_else(|| resolved_hunk.source.abs.exists());
                if exists {
                    if virtual_content.is_none() {
                        if let Err(error) = edit_target::check_plain_path(&resolved_hunk.source.abs)
                        {
                            return Response::from_error(&req.id, &error);
                        }
                    }
                    return Response::error(
                        &req.id,
                        "invalid_request",
                        format!(
                            "Failed to create {path}: file already exists. Use *** Update File: to modify, or *** Delete File: first if you want to replace it entirely."
                        ),
                    );
                }
                if let Err(error) = edit_target::check_new_target(&resolved_hunk.source.abs) {
                    return Response::from_error(&req.id, &error);
                }
                let after = ensure_trailing_newline(contents);
                render(&display_slash(&resolved_hunk.source.abs), "", &after);
                virtual_files.insert(resolved_hunk.source.abs.clone(), Some(after));
            }
            Hunk::Delete { path } => {
                let before = match read_preview_content(
                    &virtual_files,
                    &resolved_hunk.source.abs,
                    "delete",
                    path,
                ) {
                    Ok(content) => content,
                    Err(error) => return Response::error(&req.id, "invalid_request", error),
                };
                render(&display_slash(&resolved_hunk.source.abs), &before, "");
                virtual_files.insert(resolved_hunk.source.abs.clone(), None);
            }
            Hunk::Update {
                path,
                chunks,
                move_path: _,
            } => {
                let source = &resolved_hunk.source.abs;
                let mut document = virtual_documents.remove(source);
                let before = if !virtual_files.contains_key(source)
                    && aft_documents::Format::from_name(source).is_some()
                {
                    match edit_target::read(ctx, source) {
                        Ok(read) => {
                            document = read.document;
                            read.text
                        }
                        Err(error) => return error.response(req, path),
                    }
                } else {
                    match read_preview_content(&virtual_files, source, "update", path) {
                        Ok(content) => content,
                        Err(error) => return Response::error(&req.id, "invalid_request", error),
                    }
                };
                let patched = match apply_update_chunks_reporting(
                    &before,
                    &path_string(&resolved_hunk.source.abs),
                    chunks,
                    |_, _| {},
                ) {
                    Ok(content) => content,
                    Err(error) => {
                        return Response::error(
                            &req.id,
                            "invalid_request",
                            format!("Failed to update {path}: {error}"),
                        );
                    }
                };
                let mut after = patched.content;
                let target = resolved_hunk
                    .move_dest
                    .as_ref()
                    .unwrap_or(&resolved_hunk.source);
                if let Some(document) = document {
                    if resolved_hunk.move_dest.is_some() {
                        let error = edit_target::refused(
                            "AFT can patch this document in place. Move the file separately.",
                        );
                        return Response::from_error(&req.id, &error);
                    }
                    if before != after {
                        let edited =
                            match document.prepare(source, &after, &patched.line_changes, None) {
                                Ok(edited) => edited,
                                Err(error) => return Response::from_error(&req.id, &error),
                            };
                        after.clone_from(&edited.text.text);
                        let mut details = json!({"path": path_string(source)});
                        edit_target::attach_report(&mut details, &document, &edited);
                        document_files.push(details);
                        virtual_documents
                            .insert(source.clone(), edit_target::Document::for_preview(edited));
                    } else {
                        virtual_documents.insert(source.clone(), document);
                    }
                }
                render(&display_slash(&target.abs), &before, &after);
                if resolved_hunk.move_dest.is_some() {
                    virtual_files.insert(resolved_hunk.source.abs.clone(), None);
                }
                virtual_files.insert(target.abs.clone(), Some(after));
            }
        }
    }

    let mut preview_diff = question_diff.map_or_else(String::new, |diff| diff.finish());
    for (index, patch) in patches.into_iter().enumerate() {
        if index > 0 {
            budget.separator(&mut preview_diff, "\n");
        }
        if let Some(patch) = patch {
            preview_diff.push_str(&patch);
        }
    }
    let mut result = json!({
        "preview": true,
        "preview_diff": preview_diff,
        "affected_paths": affected_abs,
        "affected_rel_paths": affected_rel,
        "filepath": filepath,
    });
    if !document_files.is_empty() {
        result["document_files"] = json!(document_files);
    }
    budget.finish(&mut result);
    if let Some(files) = permission_files {
        for (&path, version) in &files {
            if version.check(path).is_err() {
                return super::edit_approval::stale(&req.id);
            }
        }
        if let Err(response) = super::edit_approval::versions(
            &req.id,
            files.iter().map(|(&path, version)| (path, version)),
        ) {
            return response;
        }
        super::edit_approval::remember_targets(resolved.iter().flat_map(|hunk| {
            std::iter::once(&hunk.source)
                .chain(hunk.move_dest.as_ref())
                .map(|path| (path.written.as_path(), path.abs.as_path()))
        }));
    }
    Response::success(&req.id, result)
}

fn ensure_trailing_newline(content: &str) -> String {
    if content.ends_with('\n') {
        content.to_string()
    } else {
        format!("{content}\n")
    }
}

fn add_failure(failures: &mut Vec<Value>, path: &str, error: String) {
    failures.push(json!({ "path": path, "error": error }));
}

/// Check the final content of every file this patch created and still exists,
/// including why a compiler confirmation could not establish its validity.
///
/// The check runs once per file after all hunks, because a later hunk in the
/// same patch can fix, break, move or delete a file an earlier hunk created.
fn created_file_syntax_checks(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    created: &HashMap<PathBuf, usize>,
) -> HashMap<PathBuf, edit::CreatedFileSyntax> {
    created
        .keys()
        .filter_map(|path| {
            let content = edit::mutation::read_regular_text(path).ok()?;
            let check = edit::check_created_file_syntax(tool_policy, path, &content);
            Some((path.clone(), check))
        })
        .collect()
}

/// Put each notice about one file directly under that file's reply line.
///
/// The created-file syntax notice does not name its file, and a patch can create
/// several. `created` maps each created file to the index of the reply line
/// that created it ("Created" or "Updated and moved"). `overtaken` maps each
/// file someone else changed or deleted to its reply line and its notice.
fn insert_file_notices(
    output_lines: &mut Vec<String>,
    created: &HashMap<PathBuf, usize>,
    checks: &HashMap<PathBuf, edit::CreatedFileSyntax>,
    overtaken: HashMap<PathBuf, (usize, String)>,
) {
    let mut notices: Vec<(usize, String)> = checks
        .iter()
        .filter_map(|(path, check)| {
            let notice = if let Some(line) = check.first_error_line {
                edit::created_file_syntax_error_notice(line as u64)
            } else {
                edit::syntax_unknown_notice(check.skipped_reason?)
            };
            Some((*created.get(path)?, notice))
        })
        .chain(overtaken.into_values())
        .collect();
    // Insert from the bottom up so earlier reply-line indices stay valid.
    notices.sort_by(|a, b| b.0.cmp(&a.0));
    for (reply_index, notice) in notices {
        output_lines.insert(reply_index + 1, notice);
    }
}

fn failure_paths(failures: &[Value]) -> String {
    failures
        .iter()
        .filter_map(|failure| failure.get("path").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(", ")
}

fn apply_add(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    req: &RawRequest,
    ctx: &AppContext,
    resolved: &ResolvedHunk,
    _path: &str,
    contents: &str,
    op_id: &str,
    backed_paths: &mut HashSet<PathBuf>,
    write_warnings: &mut Vec<String>,
    admission: &PatchAdmission,
) -> Result<AppliedHunkResult, UpdateFailure> {
    admission.check_destination(&resolved.source)?;
    if resolved.source.abs.exists() {
        let file = &resolved.source.abs;
        super::edit_target::check_plain_path(file)
            .map_err(|error| UpdateFailure::not_text(&error))?;
        if let Ok(bytes) = edit::mutation::read_regular(file) {
            edit::text_target::require_text(file, &bytes)
                .map_err(|error| UpdateFailure::not_text(&error))?;
        }
        return Err(
            "file already exists. Use *** Update File: to modify, or *** Delete File: first if you want to replace it entirely."
                .to_string().into(),
        );
    }

    super::edit_target::check_new_target(&resolved.source.abs)
        .map_err(|error| UpdateFailure::not_text(&error))?;

    let after = ensure_trailing_newline(contents);
    let written = write_patched_file(
        tool_policy,
        req,
        ctx,
        &resolved.source,
        &after,
        op_id,
        &format!(
            "{}: file created by add hunk",
            req.host_tool_names().patch()
        ),
        backed_paths,
        true,
        write_warnings,
        admission,
        PatchTarget::Absent,
    )?;
    Ok(AppliedHunkResult {
        index: 0,
        kind: "add",
        file_path: resolved.source.abs.clone(),
        display_path: resolved.source.abs.clone(),
        move_path: None,
        before: String::new(),
        after: written.final_content,
        delete_lines: None,
        rollback_skipped_reason: None,
        loose_match_notices: Vec::new(),
        format_skipped_reason: written.format_skipped_reason,
        document: None,
    })
}

fn apply_delete(
    req: &RawRequest,
    ctx: &AppContext,
    resolved: &ResolvedHunk,
    _path: &str,
    op_id: &str,
    backed_paths: &mut HashSet<PathBuf>,
    admission: &PatchAdmission,
) -> Result<AppliedHunkResult, String> {
    admission.check_presence(&resolved.source)?;
    if !resolved.source.abs.exists() {
        return Err("file not found".to_string());
    }
    if !resolved.source.abs.is_file() {
        return Err("not a regular file".to_string());
    }

    let mut seen = edit::mutation::Version::without_content(&resolved.source.abs);
    let before = edit::mutation::read_regular_text(&resolved.source.abs)
        .map_err(|error| format!("failed to read before delete: {error}"))?;
    admission.check_bytes(&resolved.source, before.as_bytes())?;
    seen.set_bytes(before.as_bytes().into());
    let deletions = line_count(&before);
    delete_file_with_backup(req, ctx, &resolved.source.abs, op_id, backed_paths, &seen)?;
    admission.installed(&resolved.source.abs, None);
    admission.written(&resolved.source.abs);
    Ok(AppliedHunkResult {
        index: 0,
        kind: "delete",
        file_path: resolved.source.abs.clone(),
        display_path: resolved.source.abs.clone(),
        move_path: None,
        before,
        after: String::new(),
        delete_lines: Some(deletions),
        rollback_skipped_reason: None,
        loose_match_notices: Vec::new(),
        format_skipped_reason: None,
        document: None,
    })
}

/// `target_created_in_call` is true when the file this hunk writes (the move
/// destination, or the source when there is no move) did not exist before
/// this patch started.
fn apply_update(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    req: &RawRequest,
    ctx: &AppContext,
    resolved: &ResolvedHunk,
    chunks: &[crate::patch::parser::UpdateFileChunk],
    op_id: &str,
    backed_paths: &mut HashSet<PathBuf>,
    target_created_in_call: bool,
    write_warnings: &mut Vec<String>,
    admission: &PatchAdmission,
    failure_index: usize,
) -> Result<AppliedHunkResult, UpdateFailure> {
    use super::edit_target;

    let path = &resolved.source.abs;
    admission.check_presence(&resolved.source)?;
    let edit_target::Source {
        text: original,
        observation,
        document,
    } = edit_target::read_checked(ctx, path, |bytes| {
        admission
            .check_bytes(&resolved.source, bytes)
            .map_err(edit_target::refused)
    })
    .map_err(|error| match error {
        edit_target::ReadError::Io(error) => format!("failed to read file: {error}").into(),
        edit_target::ReadError::Refused(error) => UpdateFailure::not_text(&error),
    })?;
    let patched = apply_update_chunks_reporting(
        &original,
        &path_string(&resolved.source.abs),
        chunks,
        |hunk_index, miss| {
            super::report_file_page_failure(super::FilePageFailure::PatchMiss {
                path: &resolved.source.abs,
                failure_index,
                hunk_index,
                miss,
            });
        },
    )?;

    if let Some(document) = document {
        if resolved.move_dest.is_some() {
            return Err(
                "AFT can patch this document in place. Move the file separately."
                    .to_string()
                    .into(),
            );
        }
        let mut details = json!({});
        let after = if patched.content == original {
            original.clone()
        } else {
            let edited = document
                .prepare(
                    path,
                    &patched.content,
                    &patched.line_changes,
                    Some(
                        admission
                            .document_authors
                            .borrow_mut()
                            .entry(path.clone())
                            .or_default(),
                    ),
                )
                .map_err(|err| UpdateFailure::not_text(&err))?;
            let mut snapshot_taken = false;
            let written = edit_target::write_admitted(ctx, path, &observation, &edited, || {
                if !backed_paths.contains(path) {
                    let label = format!("{}: pre-update backup", req.host_tool_names().patch());
                    edit::snapshot_observed_admitted(
                        ctx,
                        req.session(),
                        path,
                        &label,
                        Some(op_id),
                        &observation,
                    )?;
                    snapshot_taken = true;
                } else {
                    ctx.backup().lock().expect_content_in_step(
                        req.session(),
                        op_id,
                        path,
                        &edited.bytes,
                    );
                }
                Ok(())
            });
            match written {
                Ok(warnings) => {
                    backed_paths.insert(path.clone());
                    admission.installed(path, Some(&edited.bytes));
                    write_warnings.extend(warnings);
                }
                Err(error) => {
                    if snapshot_taken {
                        discard_latest_backup(ctx, req, op_id, path);
                    }
                    return Err(UpdateFailure::not_text(&error));
                }
            }
            edit_target::attach_report(&mut details, &document, &edited);
            edited.text.text
        };
        admission.written(path);
        Ok(AppliedHunkResult {
            index: 0,
            kind: "update",
            file_path: path.clone(),
            display_path: path.clone(),
            move_path: None,
            before: original,
            after,
            delete_lines: None,
            rollback_skipped_reason: None,
            loose_match_notices: Vec::new(),
            format_skipped_reason: None,
            document: Some(details),
        })
    } else if let Some(dest) = &resolved.move_dest {
        apply_move_update(
            tool_policy,
            req,
            ctx,
            resolved,
            dest,
            original,
            observation.seen(),
            patched.content,
            op_id,
            backed_paths,
            target_created_in_call,
            write_warnings,
            admission,
        )
    } else {
        let written = write_patched_file(
            tool_policy,
            req,
            ctx,
            &resolved.source,
            &patched.content,
            op_id,
            &format!("{}: pre-update backup", req.host_tool_names().patch()),
            backed_paths,
            target_created_in_call,
            write_warnings,
            admission,
            PatchTarget::Read(&original, &observation),
        )?;
        Ok(AppliedHunkResult {
            index: 0,
            kind: "update",
            file_path: resolved.source.abs.clone(),
            display_path: resolved.source.abs.clone(),
            move_path: None,
            before: original,
            after: written.final_content,
            delete_lines: None,
            rollback_skipped_reason: written.rollback_skipped_reason,
            loose_match_notices: Vec::new(),
            format_skipped_reason: written.format_skipped_reason,
            document: None,
        })
    }
    .map(|mut applied| {
        applied.loose_match_notices = patched.loose_match_notices;
        applied
    })
}

fn apply_move_update(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    req: &RawRequest,
    ctx: &AppContext,
    resolved: &ResolvedHunk,
    dest: &ResolvedPath,
    original: String,
    source_seen: &edit::mutation::Version,
    new_content: String,
    op_id: &str,
    backed_paths: &mut HashSet<PathBuf>,
    dest_created_in_call: bool,
    write_warnings: &mut Vec<String>,
    admission: &PatchAdmission,
) -> Result<AppliedHunkResult, UpdateFailure> {
    let source = &resolved.source.abs;
    let case_only = edit::case_rename::is_case_only_alias(source, &dest.abs);
    admission.check_destination(dest)?;
    if !case_only
        && !fs::symlink_metadata(&dest.abs)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Err("move: destination is no longer absent; file was not moved"
            .to_string()
            .into());
    }
    // Paths differing only by case share one original backup, not a backup
    // plus a tombstone that would delete the restored file on undo.
    let case_source_snapshot = if case_only {
        let snapshot = snapshot_for_write_once(
            req,
            ctx,
            source,
            op_id,
            true,
            None,
            "patch: case-only move source backup",
            backed_paths,
        )?;
        ctx.backup()
            .lock()
            .mark_case_change(req.session(), op_id, source, &dest.abs);
        if let Err(error) = edit::case_rename::rename(source, &dest.abs) {
            return Err(format!("move: could not change filename casing: {error}").into());
        }
        snapshot
    } else {
        false
    };
    if case_only {
        admission.remember_case_alias(source, &dest.abs);
    }
    let case_dest_marked = case_only && backed_paths.insert(dest.abs.clone());

    let mut write = |target: PatchTarget<'_>| {
        write_patched_file(
            tool_policy,
            req,
            ctx,
            dest,
            &new_content,
            op_id,
            &format!("{}: move destination backup", req.host_tool_names().patch()),
            backed_paths,
            dest_created_in_call,
            write_warnings,
            admission,
            target,
        )
    };
    let written = if case_only {
        // The rename changed the file's name and change time, so its version is
        // taken again, and a save from before that is noticed by its text.
        match edit::read_edit_source(&dest.abs) {
            Ok((text, renamed)) if text == original => write(PatchTarget::Read(&text, &renamed)),
            Ok(_) => Err(AftError::FileChangedSinceRead {
                path: path_string(source),
            }
            .to_string()),
            Err(error) => Err(format!("failed to read file: {error}")),
        }
    } else {
        write(PatchTarget::MovedFrom(source))
    };
    let written = match written {
        Ok(outcome) => outcome,
        Err(error) => {
            if case_only {
                edit::case_rename::rename(&dest.abs, source)
                    .map_err(|restore| format!("{error}; could not restore filename: {restore}"))?;
                if case_dest_marked {
                    backed_paths.remove(&dest.abs);
                }
                if case_source_snapshot {
                    discard_latest_backup(ctx, req, op_id, source);
                    backed_paths.remove(source);
                }
            }
            return Err(error.into());
        }
    };
    if let Some(reason) = written.rollback_skipped_reason {
        return Err(UpdateFailure {
            message: "move: destination changed before syntax rollback".to_string(),
            rollback_skipped_reason: Some(reason),
            refusal: None,
        });
    }
    let dest_snapshot_taken = written.snapshot_taken;

    let source_snapshot_taken = if case_only || backed_paths.contains(source) {
        false
    } else {
        if let Err(error) = edit::auto_backup(
            ctx,
            req.session(),
            &resolved.source.abs,
            &format!("{}: move source backup", req.host_tool_names().patch()),
            Some(op_id),
        ) {
            let rollback = rollback_move_destination(
                req,
                ctx,
                op_id,
                &dest.abs,
                written.created,
                dest_snapshot_taken,
                backed_paths,
                admission,
            );
            return Err(match rollback {
                Ok(()) => error.to_string(),
                Err(restore_error) => {
                    format!("{error}; destination rollback failed: {restore_error}")
                }
            }
            .into());
        }
        backed_paths.insert(resolved.source.abs.clone());
        true
    };

    let source_unbacked = ctx
        .backup()
        .lock()
        .skipped_reason_for_operation(req.session(), op_id, Some(source))
        .is_some();
    let source_unlink = if case_only {
        Ok(())
    } else {
        // The formatter can run for seconds before this, in which the source
        // can be saved. The destination doesn't have that text.
        remove_seen(source, source_seen)
    };
    if let Err(error) = source_unlink {
        if source_snapshot_taken {
            discard_latest_backup(ctx, req, op_id, &resolved.source.abs);
            backed_paths.remove(&resolved.source.abs);
        }
        let rollback = rollback_move_destination(
            req,
            ctx,
            op_id,
            &dest.abs,
            written.created,
            dest_snapshot_taken,
            backed_paths,
            admission,
        );
        return Err(match (error, rollback) {
            (ReplaceError::Changed(error), Ok(())) => format!("move: {error}"),
            (ReplaceError::Changed(_), Err(restore_error)) => format!(
                "move: {} was saved during the move, so it was kept. The destination was written too and could not be removed: {restore_error}",
                source.display()
            ),
            (ReplaceError::Failed(error), rollback) => {
                let message =
                    format!("move: failed to remove source after writing destination: {error}");
                match rollback {
                    Ok(()) => message,
                    Err(restore_error) => {
                        format!("{message}; destination rollback failed: {restore_error}")
                    }
                }
            }
        }
        .into());
    }
    if source_unbacked && !case_only {
        // The moved file is now the only copy. Undo must not take it away, nor
        // put back a file that an earlier section deleted there over it.
        if dest_snapshot_taken {
            discard_latest_backup(ctx, req, op_id, &dest.abs);
        } else {
            ctx.backup()
                .lock()
                .preserve_before_undo(req.session(), op_id, &dest.abs);
        }
    }
    if !case_only {
        admission.installed(source, None);
    }
    admission.written(&resolved.source.abs);
    ctx.lsp_notify_watched_config_file(&resolved.source.abs, FileChangeType::DELETED);

    Ok(AppliedHunkResult {
        index: 0,
        kind: "update",
        file_path: resolved.source.abs.clone(),
        display_path: dest.abs.clone(),
        move_path: Some(dest.abs.clone()),
        before: original,
        after: written.final_content,
        delete_lines: None,
        rollback_skipped_reason: None,
        loose_match_notices: Vec::new(),
        format_skipped_reason: written.format_skipped_reason,
        document: None,
    })
}

fn rollback_move_destination(
    req: &RawRequest,
    ctx: &AppContext,
    op_id: &str,
    dest: &Path,
    created: ReplacedFiles<'_>,
    dest_snapshot_taken: bool,
    backed_paths: &mut HashSet<PathBuf>,
    admission: &PatchAdmission,
) -> Result<(), String> {
    if let Some((_, error)) = created.restore(|_, _| {}).pop() {
        return Err(error);
    }
    admission.installed(dest, None);
    // Recovery data is only expendable after the destination is restored.
    if dest_snapshot_taken {
        discard_latest_backup(ctx, req, op_id, dest);
        backed_paths.remove(dest);
    }
    Ok(())
}

#[cfg(test)]
mod audit_regressions {
    use super::*;

    #[test]
    fn patch_move_restores_destination_after_source_backup_error() {
        for existed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("source.txt");
            fs::create_dir(&source).unwrap();
            let destination = dir.path().join("destination.txt");
            if existed {
                fs::write(&destination, "destination before").unwrap();
            }
            let ctx = crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config {
                    format_on_edit: false,
                    ..Default::default()
                },
            );
            let request =
                serde_json::from_value(json!({"id": "backup-error", "command": "apply_patch"}))
                    .unwrap();
            let resolved = ResolvedHunk {
                hunk: Hunk::Delete {
                    path: "source.txt".into(),
                },
                source: ResolvedPath {
                    abs: source.clone(),
                    written: source.clone(),
                    rel: "source.txt".into(),
                    language_link: None,
                },
                move_dest: None,
            };
            let dest = ResolvedPath {
                abs: destination.clone(),
                written: destination.clone(),
                rel: "destination.txt".into(),
                language_link: None,
            };
            let mut backed = HashSet::new();
            assert!(apply_move_update(
                &crate::sandbox_spawn::ToolLaunchPolicy::unconfined_for_test(),
                &request,
                &ctx,
                &resolved,
                &dest,
                "source before".into(),
                &edit::mutation::Version::read(&source),
                "destination after".into(),
                "failed-move",
                &mut backed,
                false,
                &mut Vec::new(),
                &PatchAdmission::default()
            )
            .is_err());
            if existed {
                assert_eq!(
                    fs::read_to_string(destination).unwrap(),
                    "destination before"
                );
            } else {
                assert!(!destination.exists());
            }
            assert!(source.is_dir());
            assert!(!backed.contains(&dest.abs));
        }
    }

    #[cfg(test)]
    use aft_engine::test_bridge::bash_remote::ToolLaunchPolicyTestExt as _;
}

fn report_key(applied: &AppliedHunkResult) -> String {
    if let Some(move_path) = &applied.move_path {
        format!(
            "{}\0{}",
            path_string(&applied.file_path),
            path_string(move_path)
        )
    } else {
        path_string(&applied.file_path)
    }
}

/// One entry for each reported path, in the order of their first hunks. An
/// entry goes from the text before the path's first hunk to the text after its
/// last one. It borrows both, as every hunk holds two whole files.
fn diff_entries(applied: &[AppliedHunkResult]) -> Vec<(String, DiffEntry<'_>)> {
    let mut entries: Vec<(String, DiffEntry<'_>)> = Vec::new();
    for applied_hunk in applied {
        let key = report_key(applied_hunk);
        if let Some((_, entry)) = entries.iter_mut().find(|(existing, _)| existing == &key) {
            entry.display_path = applied_hunk.display_path.clone();
            if applied_hunk.move_path.is_some() {
                entry.move_path = applied_hunk.move_path.clone();
            }
            entry.last_kind = applied_hunk.kind;
            entry.after = &applied_hunk.after;
            entry.rollback_skipped_reason = applied_hunk.rollback_skipped_reason;
            entry.hunk_count += 1;
        } else {
            entries.push((
                key,
                DiffEntry {
                    file_path: applied_hunk.file_path.clone(),
                    display_path: applied_hunk.display_path.clone(),
                    move_path: applied_hunk.move_path.clone(),
                    last_kind: applied_hunk.kind,
                    before: &applied_hunk.before,
                    after: &applied_hunk.after,
                    delete_lines: applied_hunk.delete_lines,
                    hunk_count: 1,
                    syntax_error_line: None,
                    syntax_skipped_reason: None,
                    rollback_skipped_reason: applied_hunk.rollback_skipped_reason,
                },
            ));
        }
    }
    entries
}

/// Carry each created file's final syntax verdict into its metadata entry.
fn metadata_files(
    applied: &[AppliedHunkResult],
    root: Option<&Path>,
    created_checks: &HashMap<PathBuf, edit::CreatedFileSyntax>,
) -> (String, Vec<Value>, edit::DiffBudget) {
    let mut entries = diff_entries(applied);
    let mut budget = edit::DiffBudget::new(2);
    let mut document_edits = HashMap::<&Path, Vec<&Value>>::new();
    for hunk in applied {
        if let Some(details) = &hunk.document {
            document_edits
                .entry(&hunk.display_path)
                .or_default()
                .push(details);
        }
    }

    // Carry each created file's syntax result on the last entry that
    // ends at that path, so a file reported by several entries (for example
    // moved onto, then updated) carries it once.
    let mut marked = HashSet::new();
    for (_, entry) in entries.iter_mut().rev() {
        if let Some(check) = created_checks.get(&entry.display_path) {
            if marked.insert(entry.display_path.clone()) {
                entry.syntax_error_line = check.first_error_line;
                entry.syntax_skipped_reason = check.skipped_reason;
            }
        }
    }

    let files = entries
        .into_iter()
        .map(|(_, entry)| {
            let (patch, counts) = edit::response_diff(
                &Value::Null,
                &display_slash(&entry.display_path),
                entry.before,
                entry.after,
                &mut budget,
            );
            let mut additions = counts["additions"].as_u64().unwrap() as usize;
            let mut deletions = counts["deletions"].as_u64().unwrap() as usize;
            // A lone delete counts LF-separated lines, counting a nonempty
            // unterminated final line once. Keep that deletion-only convention;
            // multiple hunks report the original-to-final line diff instead.
            if entry.hunk_count == 1 {
                if let Some(lines) = entry.delete_lines {
                    additions = 0;
                    deletions = lines;
                }
            }
            let entry_type = if entry.move_path.is_some() {
                "move"
            } else if entry.hunk_count == 1 {
                entry.last_kind
            } else if entry.before.is_empty() && !entry.after.is_empty() {
                "add"
            } else if !entry.before.is_empty() && entry.after.is_empty() {
                "delete"
            } else {
                "update"
            };
            let mut value = json!({
                "filePath": path_string(&entry.file_path),
                "relativePath": relative_path(&entry.display_path, root),
                "type": entry_type,
                "patch": patch,
                "additions": additions,
                "deletions": deletions,
            });
            if let Some(move_path) = entry.move_path {
                value["movePath"] = json!(display_slash(&move_path));
            }
            if let Some(line) = entry.syntax_error_line {
                value[edit::CREATED_SYNTAX_ERROR_LINE_FIELD] = json!(line);
            }
            edit::append_syntax_skipped_reason(&mut value, entry.syntax_skipped_reason);
            if let Some(reason) = entry.rollback_skipped_reason {
                value["syntax_valid"] = json!(false);
                value["rolled_back"] = json!(false);
                value["rollback_skipped_reason"] = json!(reason);
            }
            if let Some(edits) = document_edits.remove(entry.display_path.as_path()) {
                value["document_edits"] = json!(edits);
            }
            value
        })
        .collect::<Vec<_>>();

    let mut diff = String::new();
    for patch in files
        .iter()
        .filter_map(|file| file.get("patch").and_then(Value::as_str))
        .filter(|patch| !patch.is_empty())
    {
        if !diff.is_empty() {
            budget.separator(&mut diff, "\n");
        }
        diff.push_str(patch);
    }

    (diff, files, budget)
}

fn final_writes<'a>(
    applied: &'a [AppliedHunkResult],
    resolved: &'a [ResolvedHunk],
) -> BTreeMap<&'a Path, (PostWriteFile<'a>, &'a str)> {
    let mut final_writes = BTreeMap::new();
    for hunk in applied {
        if hunk.move_path.is_some() {
            final_writes.remove(hunk.file_path.as_path());
        }
        if hunk.document.is_some()
            || hunk.kind == "delete"
            || hunk.format_skipped_reason.as_deref() == Some("file_deleted")
        {
            final_writes.remove(hunk.display_path.as_path());
        } else {
            let path = hunk.display_path.as_path();
            let source = &resolved[hunk.index];
            let link = source.source.language_link.as_deref();
            let name = match &source.hunk {
                Hunk::Update { path, .. } | Hunk::Add { path, .. } | Hunk::Delete { path } => path,
            };
            final_writes.insert(
                path,
                (
                    PostWriteFile::new(path, link, Path::new(name)),
                    hunk.after.as_str(),
                ),
            );
        }
    }
    final_writes
}

fn apply_patch(
    req: &RawRequest,
    ctx: &AppContext,
    resolved: &[ResolvedHunk],
    mutation: &mut Option<crate::runtime_drain::FileMutationGuard<'_>>,
) -> Response {
    let admission = match PatchAdmission::acquire(req, resolved) {
        Ok(admission) => admission,
        Err(response) => return response,
    };
    if let Err(message) = validate_move_destinations(resolved) {
        return Response::error(&req.id, "invalid_request", message);
    }
    let tool_policy = &crate::sandbox_spawn::ToolLaunchPolicy::for_request(ctx);

    let op_id = crate::backup::new_op_id();
    let mut backed_paths = HashSet::new();
    let mut output_lines = Vec::new();
    let mut failures = Vec::new();
    let mut applied = Vec::new();
    // Warnings from every file write, including writes of hunks that failed.
    let mut write_warnings: Vec<String> = Vec::new();
    // Files this patch created that still exist, each mapped to the index of
    // the reply line that created it. A later hunk that deletes or moves the
    // file away removes it; the syntax check reads the final content after
    // the loop.
    let mut created: HashMap<PathBuf, usize> = HashMap::new();
    // Files someone else changed or deleted before they could be formatted, each
    // with the reply line of the last hunk that wrote it and the notice to put there.
    let mut overtaken: HashMap<PathBuf, (usize, String)> = HashMap::new();
    let several_files = resolved
        .iter()
        .map(|hunk| &hunk.source.abs)
        .collect::<HashSet<_>>()
        .len()
        > 1;
    let overtaken_notice = |result: &AppliedHunkResult, path: &str| {
        edit::overtaken_edit_notice(
            result.format_skipped_reason.as_deref(),
            several_files.then_some(path),
        )
    };
    let mut deleted = HashSet::new();
    // On a case-insensitive disk, the delete and move may spell the same file
    // differently. Remember the original name before deleting it so undo keeps
    // the delete backup instead of treating the replacement as a new file to remove.
    let initial_paths: HashMap<_, _> = resolved
        .iter()
        .filter_map(|hunk| match &hunk.hunk {
            Hunk::Delete { .. } => Some(&hunk.source.abs),
            _ => hunk.move_dest.as_ref().map(|dest| &dest.abs),
        })
        .map(|path| (path, normalize_resolved_path(path.clone())))
        .collect();

    for (index, resolved_hunk) in resolved.iter().enumerate() {
        admission.index.set(index);
        match &resolved_hunk.hunk {
            Hunk::Add { path, contents } => {
                match apply_add(
                    tool_policy,
                    req,
                    ctx,
                    resolved_hunk,
                    path,
                    contents,
                    &op_id,
                    &mut backed_paths,
                    &mut write_warnings,
                    &admission,
                ) {
                    Ok(mut result) => {
                        result.index = index;
                        created.insert(resolved_hunk.source.abs.clone(), output_lines.len());
                        if let Some(notice) = overtaken_notice(&result, path) {
                            overtaken.insert(
                                resolved_hunk.source.abs.clone(),
                                (output_lines.len(), notice),
                            );
                        }
                        output_lines.push(format!("Created {path}"));
                        applied.push(result);
                    }
                    Err(error) => {
                        output_lines.push(format!("Failed to create {path}: {}", error.message));
                        failures.push(error.into_report(path));
                    }
                }
            }
            Hunk::Delete { path } => {
                match apply_delete(
                    req,
                    ctx,
                    resolved_hunk,
                    path,
                    &op_id,
                    &mut backed_paths,
                    &admission,
                ) {
                    Ok(mut result) => {
                        result.index = index;
                        created.remove(&resolved_hunk.source.abs);
                        overtaken.remove(&resolved_hunk.source.abs);
                        deleted.insert(&initial_paths[&resolved_hunk.source.abs]);
                        output_lines.push(format!("Deleted {path}"));
                        applied.push(result);
                    }
                    Err(error) => {
                        output_lines.push(format!("Failed to delete {path}: {error}"));
                        add_failure(&mut failures, path, error);
                    }
                }
            }
            Hunk::Update {
                path,
                move_path,
                chunks,
            } => {
                let target_created_in_call = match &resolved_hunk.move_dest {
                    Some(dest) => {
                        if deleted.contains(&initial_paths[&dest.abs]) {
                            backed_paths.insert(dest.abs.clone());
                        }
                        created.contains_key(&dest.abs) || !dest.abs.exists()
                    }
                    None => created.contains_key(&resolved_hunk.source.abs),
                };
                match apply_update(
                    tool_policy,
                    req,
                    ctx,
                    resolved_hunk,
                    chunks,
                    &op_id,
                    &mut backed_paths,
                    target_created_in_call,
                    &mut write_warnings,
                    &admission,
                    failures.len(),
                ) {
                    Ok(mut result) => {
                        result.index = index;
                        if let Some(notice) =
                            overtaken_notice(&result, move_path.as_deref().unwrap_or(path))
                        {
                            overtaken
                                .insert(result.display_path.clone(), (output_lines.len(), notice));
                        }
                        if let (Some(dest), Some(move_path)) = (&resolved_hunk.move_dest, move_path)
                        {
                            created.remove(&resolved_hunk.source.abs);
                            if target_created_in_call {
                                created.insert(dest.abs.clone(), output_lines.len());
                            }
                            output_lines.push(format!("Updated and moved {path} → {move_path}"));
                        } else {
                            output_lines.push(format!("Updated {path}"));
                        }
                        output_lines.append(&mut result.loose_match_notices);
                        applied.push(result);
                    }
                    Err(error) => {
                        output_lines.push(format!("Failed to update {path}: {}", error.message));
                        failures.push(error.into_report(path));
                    }
                }
            }
        }
        admission.finish_hunk();
        crate::tool_progress::report();
    }

    drop(admission);
    if let Some(mutation) = mutation {
        mutation.writes_finished();
    }
    let params = command_params(req);
    let lsp = if patch_diagnostics::wants_diagnostics(params) {
        // A surviving importer's diagnostics must see files added or removed
        // by the patch before the server analyzes the importer's new text.
        // Assigning None drops the mutation guard and releases it now.
        *mutation = None;
        patch_diagnostics::collect(
            ctx,
            params,
            final_writes(&applied, resolved).values().copied(),
        )
    } else {
        None
    };
    let created_checks = created_file_syntax_checks(tool_policy, &created);
    insert_file_notices(&mut output_lines, &created, &created_checks, overtaken);

    if !failures.is_empty() {
        let partial = failures.len() < resolved.len();
        let failed_list = failure_paths(&failures);
        let summary = if partial {
            partial_patch_summary(
                resolved.len() - failures.len(),
                resolved.len(),
                &failed_list,
            )
        } else {
            format!(
                "Patch failed — none of the {} hunk(s) applied: {failed_list}.",
                resolved.len()
            )
        };
        output_lines.push(summary);
    }

    for result in &applied {
        let input_paths = match &resolved[result.index].hunk {
            Hunk::Add { path, .. } | Hunk::Delete { path } => (path.as_str(), None),
            Hunk::Update {
                path, move_path, ..
            } => match move_path {
                Some(dest) => (dest.as_str(), Some(path.as_str())),
                None => (path.as_str(), None),
            },
        };
        crate::edit::report_file_with_input_paths(
            &result.display_path.to_string_lossy(),
            result
                .move_path
                .as_ref()
                .and_then(|_| result.file_path.to_str()),
            Some(&result.before),
            Some(&result.after),
            if result.move_path.is_some() {
                "moved"
            } else {
                match result.kind {
                    "add" => "created",
                    "delete" => "deleted",
                    _ => "modified",
                }
            },
            Some(input_paths),
        );
    }
    let root = project_root_for_relative_paths(ctx);
    let (diff, mut files, budget) = metadata_files(&applied, root.as_deref(), &created_checks);
    // A partial patch keeps successful writes, but is not a completed project
    // mutation. Do not run checkers when any hunk failed or rolled back.
    if failures.is_empty() {
        // A file behind a link is checked under the name that tells its language.
        let checked_path =
            |hunk: &AppliedHunkResult| match &resolved[hunk.index].source.language_link {
                Some(link) if hunk.move_path.is_none() => link.clone(),
                _ => hunk.display_path.clone(),
            };
        let paths: Vec<PathBuf> = applied
            .iter()
            .filter(|hunk| {
                hunk.document.is_none() && hunk.kind != "delete" && hunk.display_path.is_file()
            })
            .map(checked_path)
            .collect();
        if let Some(validation) =
            edit::validate_written_files(tool_policy, &paths, &ctx.config(), command_params(req))
        {
            for file in &mut files {
                let path = file
                    .get("movePath")
                    .or_else(|| file.get("filePath"))
                    .and_then(Value::as_str)
                    .map(PathBuf::from);
                if let Some(path) = path {
                    let hunk = applied.iter().rev().find(|hunk| hunk.display_path == path);
                    validation.append_to(&hunk.map_or(path, checked_path), file);
                }
            }
            output_lines.push(validation.summary());
        }
    }
    let output = output_lines.join("\n");

    if applied.is_empty() && !failures.is_empty() {
        let refusal = (failures.len() == 1 && failures[0]["code"] == "not_a_text_file")
            .then(|| failures[0].clone());
        let mut data = json!({
            "output": output,
            "complete": false,
            "all_failed": true,
            "partial": false,
            "failures": failures,
            "metadata": { "diff": "", "files": [] },
        });
        if !write_warnings.is_empty() {
            data["warnings"] = json!(write_warnings);
        }
        if let Some(refusal) = refusal {
            data["path"] = refusal["path"].clone();
            data["kind"] = refusal["kind"].clone();
            return Response::error_with_data(
                &req.id,
                "not_a_text_file",
                refusal["error"].as_str().unwrap_or(&output),
                data,
            );
        }
        return Response::error_with_data(
            req.id.clone(),
            "apply_patch_failed",
            output.clone(),
            data,
        );
    }

    let complete = failures.is_empty();
    let title = if complete {
        format!("Applied {} hunks", resolved.len())
    } else {
        format!("Applied {} of {} hunks", applied.len(), resolved.len())
    };

    let mut result = json!({
        "output": output,
        "title": title,
        "complete": complete,
        "partial": !complete,
        "all_failed": false,
        "failures": failures,
        "metadata": { "diff": diff, "files": files },
    });
    if let Some(lsp) = lsp {
        lsp.append_to(&mut result);
    }
    budget.finish(&mut result);
    if !write_warnings.is_empty() {
        result["warnings"] = json!(write_warnings);
    }
    edit::attach_backup_skipped_reason(&mut result, ctx, req.session(), &op_id, None);
    Response::success(&req.id, result)
}

fn partial_patch_summary(applied: usize, total: usize, failed_list: &str) -> String {
    let hint = aft_base::host_tool_names::offered_reply_name("aft_safety")
        .map_or_else(String::new, |tool| {
            format!("; use `{tool}` to revert if you want to abort")
        });
    format!(
        "Patch partially applied — {applied} of {total} hunk(s) succeeded. Failed: {failed_list}. Successful changes are kept{hint}."
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn reply_catalog_partial_patch_safety_advice() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let safety = if bare { "safety" } else { "aft_safety" };
            assert_eq!(super::partial_patch_summary(1, 2, "aft_safety.rs"), format!("Patch partially applied — 1 of 2 hunk(s) succeeded. Failed: aft_safety.rs. Successful changes are kept; use `{safety}` to revert if you want to abort."), "{catalog}");
        });
    }

    use super::*;

    #[test]
    fn patch_syntax_rollback_conflict_preserves_later_bytes() {
        for with_move in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("before.ts");
            let destination = temp.path().join("BEFORE.ts");
            let target = if with_move { &destination } else { &source };
            let original = "const value = 1;\n";
            let invalid = "const value = {;\n";
            let later = "const value = 2;\n";
            fs::write(&source, original).unwrap();
            // A move to a new file does not run syntax rollback. A case-only
            // move on a case-insensitive volume still edits existing bytes.
            if with_move && !destination.exists() {
                continue;
            }
            let ctx = crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config {
                    project_root: Some(temp.path().to_path_buf()),
                    storage_dir: Some(temp.path().join("state")),
                    format_on_edit: false,
                    ..Default::default()
                },
            );
            let move_directive = if with_move {
                "*** Move to: BEFORE.ts\n"
            } else {
                ""
            };
            let req = RawRequest {
                id: "patch-rollback-conflict".into(),
                command: "apply_patch".into(),
                params: json!({"patch_text": format!(
                    "*** Begin Patch\n*** Update File: before.ts\n{move_directive}@@\n-{original}+{invalid}*** End Patch"
                )}),
                lsp_hints: None,
                session_id: None,
            };
            let hook_target = target.clone();
            let response =
                aft_engine::test_bridge::search_misc::edit::with_before_syntax_rollback_for_test(
                    move || {
                        assert_eq!(fs::read_to_string(&hook_target).unwrap(), invalid);
                        fs::write(&hook_target, later).unwrap();
                    },
                    || serde_json::to_value(handle_apply_patch(&req, &ctx)).unwrap(),
                );
            assert_eq!(fs::read_to_string(target).unwrap(), later);
            if with_move {
                let names: Vec<_> = fs::read_dir(temp.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect();
                assert!(names.iter().any(|name| name == "BEFORE.ts"));
                assert!(!names.iter().any(|name| name == "before.ts"));
                assert_eq!(response["success"], false, "{response}");
                assert_eq!(
                    response["failures"][0]["rollback_skipped_reason"],
                    "file_changed"
                );
                assert_eq!(
                    response["failures"][0]["error"],
                    "move: destination changed before syntax rollback"
                );
            } else {
                assert_eq!(response["success"], true, "{response}");
                let file = &response["metadata"]["files"][0];
                assert_eq!(file["syntax_valid"], false);
                assert_eq!(file["rolled_back"], false);
                assert_eq!(file["rollback_skipped_reason"], "file_changed");
            }
        }
    }

    /// Runs a patch that changes `source.txt` and moves it to `moved.txt`,
    /// while something else happens right before the source is deleted.
    fn move_with(before_removal: fn(&Path)) -> (tempfile::TempDir, Value) {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.txt");
        fs::write(&source, "old\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(temp.path().to_path_buf()),
                storage_dir: Some(temp.path().join("state")),
                format_on_edit: false,
                ..Default::default()
            },
        );
        let req = RawRequest {
            id: "move-with-save".into(),
            command: "apply_patch".into(),
            params: json!({"patch_text": "*** Begin Patch\n*** Update File: source.txt\n*** Move to: moved.txt\n@@\n-old\n+new\n*** End Patch"}),
            lsp_hints: None,
            session_id: None,
        };
        let root = temp.path().to_path_buf();
        edit::mutation::set_before_check(
            &source,
            Some(std::sync::Arc::new(move || {
                // The hook also runs when the patch starts.
                if root.join("moved.txt").exists() {
                    before_removal(&root);
                }
            })),
        );
        let response = serde_json::to_value(handle_apply_patch(&req, &ctx)).unwrap();
        edit::mutation::set_before_check(&source, None);
        assert!(ctx
            .backup()
            .lock()
            .try_history(req.session(), &source)
            .unwrap()
            .is_empty());
        (temp, response)
    }

    #[test]
    fn last_moment_save_survives_patch_delete() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.txt");
        fs::write(&source, "old\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(temp.path().to_path_buf()),
                storage_dir: Some(temp.path().join("state")),
                ..Default::default()
            },
        );
        let req: RawRequest = serde_json::from_value(json!({
            "id": "delete-with-save", "command": "apply_patch",
            "patch_text": "*** Begin Patch\n*** Delete File: source.txt\n*** End Patch",
        }))
        .unwrap();
        let saved = source.clone();
        edit::mutation::set_before_last_look(
            &source,
            Some(std::sync::Arc::new(move || {
                fs::write(&saved, "saved meanwhile\n").unwrap();
            })),
        );
        let response = serde_json::to_value(handle_apply_patch(&req, &ctx)).unwrap();
        edit::mutation::set_before_last_look(&source, None);
        assert_eq!(fs::read_to_string(&source).unwrap(), "saved meanwhile\n");
        assert_eq!(response["success"], false, "{response}");
        assert!(
            response["failures"][0]["error"]
                .as_str()
                .unwrap()
                .contains("changed on disk"),
            "{response}"
        );
        assert!(ctx
            .backup()
            .lock()
            .try_history(req.session(), &source)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_source_saved_during_its_move_is_kept() {
        let (temp, response) =
            move_with(|root| fs::write(root.join("source.txt"), "saved meanwhile\n").unwrap());
        let source = fs::read_to_string(temp.path().join("source.txt")).unwrap();
        assert_eq!(source, "saved meanwhile\n");
        // Nothing of the hunk stays, so it can be sent again.
        assert!(!temp.path().join("moved.txt").exists());
        assert_eq!(response["success"], false, "{response}");
        let error = response["failures"][0]["error"].as_str().unwrap();
        assert!(error.starts_with("move: "), "{error}");
        assert!(
            error.ends_with("source.txt changed on disk after this call read it; nothing was written. Read the file again and retry."),
            "{error}"
        );
    }

    #[test]
    fn a_failed_move_keeps_a_destination_that_was_saved_too() {
        let (temp, response) = move_with(|root| {
            for name in ["source.txt", "moved.txt"] {
                fs::write(root.join(name), "saved meanwhile\n").unwrap();
            }
        });
        for name in ["source.txt", "moved.txt"] {
            let text = fs::read_to_string(temp.path().join(name)).unwrap();
            assert_eq!(text, "saved meanwhile\n", "{name}");
        }
        let error = response["failures"][0]["error"].as_str().unwrap();
        assert!(
            error.ends_with("source.txt was saved during the move, so it was kept. The destination was written too and could not be removed: it no longer holds what AFT wrote, so it was left as it is"),
            "{error}"
        );
    }

    /// Applies a patch whose text doesn't parse, and makes the replacement
    /// number `failing` fail by taking away the file with the new content.
    #[cfg(unix)]
    fn patch_with_a_failing_write(failing: usize) -> (tempfile::TempDir, u64, Value) {
        use std::os::unix::fs::MetadataExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("value.ts");
        fs::write(&file, "const value = 1;\n").unwrap();
        let inode = fs::metadata(&file).unwrap().ino();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(temp.path().to_path_buf()),
                storage_dir: Some(temp.path().join("state")),
                format_on_edit: false,
                ..Default::default()
            },
        );
        let req = RawRequest {
            id: "failing-write".into(),
            command: "apply_patch".into(),
            params: json!({"patch_text": "*** Begin Patch\n*** Update File: value.ts\n@@\n-const value = 1;\n+const value = {;\n*** End Patch"}),
            lsp_hints: None,
            session_id: None,
        };
        let folder = temp.path().to_path_buf();
        let replacements = AtomicUsize::new(0);
        edit::mutation::set_before_last_look(
            &file,
            Some(std::sync::Arc::new(move || {
                if replacements.fetch_add(1, Ordering::SeqCst) + 1 != failing {
                    return;
                }
                for entry in fs::read_dir(&folder).unwrap() {
                    let entry = entry.unwrap();
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".aft-source-")
                    {
                        fs::remove_file(entry.path()).unwrap();
                    }
                }
            })),
        );
        let response = serde_json::to_value(handle_apply_patch(&req, &ctx)).unwrap();
        edit::mutation::set_before_last_look(&file, None);
        assert_eq!(fs::read_to_string(&file).unwrap(), "const value = 1;\n");
        (temp, inode, response)
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_patch_write_is_not_followed_by_a_second_one() {
        use std::os::unix::fs::MetadataExt;
        let (temp, inode, response) = patch_with_a_failing_write(1);
        let error = response["failures"][0]["error"].as_str().unwrap();
        assert!(error.contains("failed to write file"), "{error}");
        // Writing the old text again would have put a new file there, also
        // over what someone saved meanwhile.
        let now = fs::metadata(temp.path().join("value.ts")).unwrap().ino();
        assert_eq!(now, inode);
    }

    #[cfg(unix)]
    #[test]
    fn a_patch_whose_syntax_rollback_failed_still_puts_the_old_text_back() {
        let (_temp, _, response) = patch_with_a_failing_write(2);
        let error = response["failures"][0]["error"].as_str().unwrap();
        assert!(
            error.contains("failed to roll back invalid edit"),
            "{error}"
        );
        assert!(!error.contains("; "), "{error}");
    }

    #[test]
    fn case_only_patch_move_keeps_one_directory_entry() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir(&root).unwrap();
        let source = root.join("Note.txt");
        let dest = root.join("note.txt");
        fs::write(&source, "old\n").unwrap();
        if !dest.exists() {
            assert!(std::env::var_os("AFT_REQUIRE_CASE_INSENSITIVE_TEST_VOLUME").is_none());
            return;
        }
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(temp.path().join("state")),
                format_on_edit: false,
                ..Default::default()
            },
        );
        let req = RawRequest {
            id: "case-only-patch".into(),
            command: "apply_patch".into(),
            params: serde_json::json!({"patch_text": "*** Begin Patch\n*** Update File: Note.txt\n*** Move to: note.txt\n@@\n-old\n+new\n*** End Patch"}),
            lsp_hints: None,
            session_id: None,
        };
        let response = serde_json::to_value(handle_apply_patch(&req, &ctx)).unwrap();
        let entries: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            response["success"], true,
            "{response}; entries: {entries:?}"
        );
        assert_eq!(
            entries,
            [std::ffi::OsString::from("note.txt")],
            "{response}"
        );
        assert_eq!(fs::read_to_string(dest).unwrap(), "new\n");
    }

    #[cfg(windows)]
    fn short_path(path: &Path) -> PathBuf {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: the input is NUL-terminated; a null output queries the buffer size.
        let size = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
        assert_ne!(
            size,
            0,
            "GetShortPathNameW: {}",
            std::io::Error::last_os_error()
        );
        let mut buffer = vec![0; size as usize];
        // SAFETY: the output buffer has the capacity reported by the first call.
        let written = unsafe { GetShortPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), size) };
        assert!(written > 0 && written < size, "GetShortPathNameW failed");
        PathBuf::from(std::ffi::OsString::from_wide(&buffer[..written as usize]))
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn metadata_relative_paths_stay_relative_under_an_aliased_root() {
        let temp = tempfile::tempdir().expect("create temporary project");
        let root = temp.path().join("project with a long name");
        fs::create_dir_all(root.join("src")).unwrap();
        let root = crate::path_identity::canonicalize_normalized(&root);
        #[cfg(unix)]
        let alias = {
            let alias = temp.path().join("alias");
            std::os::unix::fs::symlink(&root, &alias).unwrap();
            alias
        };
        #[cfg(windows)]
        let alias = short_path(&root);
        // Short names are a per-volume setting; where they are turned off,
        // GetShortPathNameW returns the long path and there is no alias to
        // test. The verbatim-prefix case below is covered by its own test.
        #[cfg(windows)]
        if alias == root {
            eprintln!("skipped: the temp volume does not create 8.3 short names");
            return;
        }
        assert_ne!(
            alias, root,
            "the fixture must exercise a distinct root spelling"
        );
        assert_eq!(crate::path_identity::canonicalize_normalized(&alias), root);

        fs::write(root.join("src/live.ts"), "export const value = 1;\n").unwrap();
        fs::write(root.join("src/deleted.ts"), "before\n").unwrap();
        fs::remove_file(root.join("src/deleted.ts")).unwrap();
        fs::create_dir_all(root.join("removed/nested")).unwrap();
        fs::write(root.join("removed/nested/gone.ts"), "before\n").unwrap();
        fs::remove_dir_all(root.join("removed")).unwrap();

        for rel in ["src/live.ts", "src/deleted.ts", "removed/nested/gone.ts"] {
            let file_path = alias.join(rel);
            let applied = [AppliedHunkResult {
                index: 0,
                file_path: file_path.clone(),
                display_path: file_path.clone(),
                move_path: None,
                kind: "delete",
                before: "before\n".into(),
                after: String::new(),
                delete_lines: Some(1),
                rollback_skipped_reason: None,
                loose_match_notices: Vec::new(),
                format_skipped_reason: None,
                document: None,
            }];
            let (_, files, _) = metadata_files(&applied, Some(&root), &HashMap::new());
            assert_eq!(files.len(), 1);
            assert_eq!(files[0]["filePath"], path_string(&file_path));
            assert_eq!(files[0]["relativePath"], rel, "metadata for {rel}");
            assert_eq!(relative_path(&root.join(rel), Some(&alias)), rel);
            #[cfg(windows)]
            assert_eq!(relative_path(&file_path, Some(&verbatim_path(&root))), rel);
        }
    }

    #[cfg(windows)]
    fn verbatim_path(path: &Path) -> PathBuf {
        PathBuf::from(format!(r"\\?\{}", path.display()))
    }

    #[test]
    fn a03_patch_final_pair_diff_bound() {
        let path = PathBuf::from("edge.ts");
        let applied: Vec<_> = ["middle\r\n", "final\n", "é\n"]
            .into_iter()
            .map(|after| AppliedHunkResult {
                index: 0,
                file_path: path.clone(),
                display_path: path.clone(),
                move_path: None,
                kind: "update",
                before: "original\n".into(),
                after: after.into(),
                delete_lines: None,
                rollback_skipped_reason: None,
                loose_match_notices: Vec::new(),
                format_skipped_reason: None,
                document: None,
            })
            .collect();
        // The report uses the hunks' own texts instead of copying whole files.
        let entries = diff_entries(&applied);
        assert_eq!(entries.len(), 1);
        assert!(std::ptr::eq(entries[0].1.before, &*applied[0].before));
        assert!(std::ptr::eq(entries[0].1.after, &*applied[2].after));
        aft_engine::test_bridge::search_misc::edit::A03_DIFF_CONSTRUCTIONS
            .with(|count| count.set(0));
        let (diff, files, _) = metadata_files(&applied, None, &HashMap::new());
        assert_eq!(
            files,
            vec![
                json!({"filePath": "edge.ts", "relativePath": "edge.ts", "type": "update", "patch": "Index: edge.ts\n===================================================================\n--- edge.ts\n+++ edge.ts\n@@ -1 +1 @@\n-original\n+é\n", "additions": 1, "deletions": 1})
            ]
        );
        assert_eq!(diff, files[0]["patch"].as_str().unwrap());
        assert_eq!(
            aft_engine::test_bridge::search_misc::edit::A03_DIFF_CONSTRUCTIONS
                .with(|count| count.get()),
            1,
            "one final aggregated pair computation"
        );
    }

    #[cfg(windows)]
    #[test]
    fn normalize_resolved_path_strips_windows_verbatim_prefix() {
        let temp = tempfile::tempdir().expect("create temporary project");
        let file = temp.path().join("src/main.rs");
        fs::create_dir_all(file.parent().expect("source directory"))
            .expect("create source directory");
        fs::write(&file, "fn main() {}\n").expect("write source file");

        let normalized = crate::path_identity::canonicalize_normalized(&file);
        let verbatim = verbatim_path(&normalized);

        assert_eq!(normalize_resolved_path(verbatim), normalized);
    }

    #[cfg(windows)]
    #[test]
    fn relative_path_matches_a_verbatim_root_to_a_normalized_file() {
        let temp = tempfile::tempdir().expect("create temporary project");
        let file = temp.path().join("src/main.rs");
        fs::create_dir_all(file.parent().expect("source directory"))
            .expect("create source directory");
        fs::write(&file, "fn main() {}\n").expect("write source file");

        let normalized_root = crate::path_identity::canonicalize_normalized(temp.path());
        let normalized_file = crate::path_identity::canonicalize_normalized(&file);

        assert_eq!(
            relative_path(&normalized_file, Some(&verbatim_path(&normalized_root))),
            "src/main.rs"
        );
    }
}

/// Handle a raw `apply_patch` request.
pub fn handle_apply_patch(req: &RawRequest, ctx: &AppContext) -> Response {
    let params = command_params(req);
    let patch_text = match params.get("patch_text").and_then(Value::as_str) {
        Some(patch_text) => patch_text,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                format!(
                    "{}: missing required param 'patch_text'",
                    req.host_tool_names().patch()
                ),
            );
        }
    };

    let hunks = match parse_patch(patch_text) {
        Ok(hunks) => hunks,
        Err(error) => {
            super::report_file_page_failure(super::FilePageFailure::PatchParse);
            return Response::error(&req.id, "invalid_request", error);
        }
    };
    if hunks.is_empty() {
        return Response::error(
            &req.id,
            "invalid_request",
            "Empty patch: no file operations found",
        );
    }

    let (resolved, affected_abs, affected_rel) = match resolve_hunks(req, ctx, hunks) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };

    if edit::wants_preview(params) {
        if let Err(message) = validate_move_destinations(&resolved) {
            return Response::error(&req.id, "invalid_request", message);
        }
        return build_preview_response(req, ctx, &resolved, affected_abs, affected_rel);
    }

    let mut mutation = Some(crate::runtime_drain::record_leaf_file_mutation(
        ctx,
        affected_abs.iter().map(|path| std::path::Path::new(path)),
    ));
    apply_patch(req, ctx, &resolved, &mut mutation)
}

#[cfg(test)]
mod diff_budget_tests {
    use super::*;

    #[test]
    fn diff_budget_apply_patch_preview_omits_large_deletion_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("large.txt");
        std::fs::write(&file, "x\n".repeat(100_000)).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(dir.path().to_owned()),
                storage_dir: Some(dir.path().join("state")),
                ..Default::default()
            },
        );
        let req = serde_json::from_value(json!({
            "id": "preview-budget", "command": "apply_patch", "preview": true,
            "patch_text": format!("*** Begin Patch\n*** Delete File: {}\n*** End Patch", file.display())
        })).unwrap();
        let response = handle_apply_patch(&req, &ctx);
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["preview"], true);
        assert_eq!(response.data["diff_preview_omitted"], true);
        assert!(response.data.get("preview_diff").is_none());
        assert_eq!(response.data["affected_paths"].as_array().unwrap().len(), 1);
        assert_eq!(std::fs::metadata(file).unwrap().len(), 200_000);
        assert!(serde_json::to_vec(&response).unwrap().len() < edit::DIFF_RESPONSE_BUDGET);
    }
}

#[cfg(test)]
mod approved_audit11 {
    use super::*;

    #[test]
    fn ambiguous_update_reports_refusal_and_preserves_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let original = "\u{feff}head\r\n  target\r\nother\r\n\ttarget\r\n";
        std::fs::write(&path, original.as_bytes()).unwrap();
        let patch = format!("*** Begin Patch\n*** Update File: {}\n@@\n-\u{feff}head\n+\u{feff}changed\n@@\n-target\n+replacement\n*** End Patch", path.display());
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                storage_dir: Some(dir.path().join("state")),
                format_on_edit: false,
                ..Default::default()
            },
        );
        let req = RawRequest {
            id: "match-guard".into(),
            command: "apply_patch".into(),
            params: serde_json::json!({"patch_text": patch, "validate": "off"}),
            lsp_hints: None,
            session_id: None,
        };
        let response = serde_json::to_value(handle_apply_patch(&req, &ctx)).unwrap();
        assert_eq!(response["code"], "apply_patch_failed", "{response}");
        assert!(response["failures"][0]["error"]
            .as_str()
            .unwrap()
            .contains("Ambiguous non-exact match"));
        assert_eq!(std::fs::read(path).unwrap(), original.as_bytes());
    }

    #[test]
    fn malformed_later_update_is_rejected_before_any_file_write() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        let original = b"\xef\xbb\xbfhead\r\nlast";
        let binary = b"\xffuntouched\r\n";
        std::fs::write(&first, original).unwrap();
        std::fs::write(&second, binary).unwrap();
        let patch = format!("*** Begin Patch\n*** Update File: {}\n@@\n-\u{feff}head\n+\u{feff}changed\n*** Update File: {}\n@@\ngarbage\n*** End Patch", first.display(), second.display());
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                storage_dir: Some(dir.path().join("state")),
                format_on_edit: false,
                ..Default::default()
            },
        );
        let req = RawRequest {
            id: "parse-guard".into(),
            command: "apply_patch".into(),
            params: serde_json::json!({"patch_text": patch, "validate": "off"}),
            lsp_hints: None,
            session_id: None,
        };
        let response = serde_json::to_value(handle_apply_patch(&req, &ctx)).unwrap();
        assert_eq!(response["code"], "invalid_request", "{response}");
        assert!(response["message"].as_str().unwrap().contains("line 8"));
        assert_eq!(std::fs::read(first).unwrap(), original);
        assert_eq!(std::fs::read(second).unwrap(), binary);
    }
}

/// Write warnings must reach the reply even when a hunk fails, so a rolled
/// back write cannot hide a recovery copy or a mode it failed to restore.
#[cfg(all(test, unix))]
mod write_warning_tests {
    use super::*;

    #[test]
    fn rolled_back_hunk_reports_its_write_warnings() {
        const CHILD: &str = "AFT_TEST_ROLLBACK_WRITE_WARNINGS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Protected roots accumulate for the life of the process. Give
            // the hard-linked fixture a small index, independent of the
            // runner's credential folders and other tests' policies.
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "commands::apply_patch::write_warning_tests::rolled_back_hunk_reports_its_write_warnings",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("HOME", home.path())
                .env_remove("SUBC_CONNECTION_FILE")
                .env_remove("XDG_RUNTIME_DIR")
                .env_remove("XDG_DATA_HOME")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "write-warning child failed: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ts");
        let original = "export const value = 1;\n";
        std::fs::write(&path, original).unwrap();
        // A second name keeps the write in place, where the mode is checked.
        std::fs::hard_link(&path, dir.path().join("b.ts")).unwrap();
        let patch = format!(
            "*** Begin Patch\n*** Update File: {}\n@@\n-export const value = 1;\n+export const value = {{;\n*** End Patch",
            path.display()
        );
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                storage_dir: Some(dir.path().join("state")),
                format_on_edit: false,
                ..Default::default()
            },
        );
        let req = RawRequest {
            id: "rollback-warnings".into(),
            command: "apply_patch".into(),
            params: serde_json::json!({"patch_text": patch, "validate": "off"}),
            lsp_hints: None,
            session_id: None,
        };
        aft_engine::test_bridge::search_misc::edit::FORCE_MODE_RESTORE_FAILURE
            .with(|forced| forced.set(true));
        let response = serde_json::to_value(handle_apply_patch(&req, &ctx)).unwrap();
        aft_engine::test_bridge::search_misc::edit::FORCE_MODE_RESTORE_FAILURE
            .with(|forced| forced.set(false));
        assert_eq!(response["code"], "apply_patch_failed", "{response}");
        assert!(
            response["failures"][0]["error"]
                .as_str()
                .unwrap()
                .contains("invalid syntax"),
            "{response}"
        );
        let warnings = response["warnings"].as_array().expect("warnings array");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.as_str().unwrap().starts_with("mode_not_restored: ")),
            "{response}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}
