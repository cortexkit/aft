//! Where a command that changes the text of an existing file writes, when the
//! caller's path may be a link.

use std::path::{Path, PathBuf};

use crate::context::AppContext;
use crate::path_identity::canonicalize_normalized;
use crate::protocol::Response;

/// Check that the call may change the text of the file at `path`, and return
/// the path to save, lock and write it under. If a link stands at `path`, that
/// is the file the link leads to: the link itself doesn't change, so an undo
/// step for it would hold none of the replaced text. Replies keep naming
/// `path`.
///
/// Commands that delete, move or restore an entry act on the link itself. They
/// use [`AppContext::validate_write_location`].
pub(crate) fn validate_content_path(
    ctx: &AppContext,
    req_id: &str,
    path: &Path,
) -> Result<PathBuf, Response> {
    let checked = ctx.validate_path(req_id, path)?;
    if !checked.is_symlink() {
        return Ok(checked);
    }
    let target = canonicalize_normalized(&checked);
    // A link that can't be followed comes back as it was.
    if target.is_symlink() {
        return Err(unresolved_link(req_id, path, &checked));
    }
    // The first check judged where the link led at that moment. Somebody can
    // have pointed it elsewhere since, so the place found now is checked too.
    ctx.validate_path(req_id, &target)
}

/// The link that the caller named as `named`, if only its name tells the
/// language of `target`, the file it leads to. Shared files are often kept
/// under names without an extension, for example `store/3f2a` behind `app.ts`.
/// Everything that is saved, locked or written still goes by `target`.
pub(crate) fn language_link(ctx: &AppContext, named: &Path, target: &Path) -> Option<PathBuf> {
    let tells_language = |path: &Path| {
        crate::parser::language_for_extension(path).is_some()
            || crate::parser::dynamic_language_for_extension(path, true).is_some()
    };
    (!tells_language(target) && tells_language(named)).then(|| ctx.resolve_relative_path(named))
}

/// The file whose text a caller also means who names the link at `path`,
/// checked as for an edit through that link. `None` if there is no link, or if
/// it leads to a folder or to nothing, because then it stands for no text.
pub(crate) fn text_behind_link(
    ctx: &AppContext,
    req_id: &str,
    path: &Path,
) -> Result<Option<PathBuf>, Response> {
    if !path.is_symlink() || !std::fs::metadata(path).is_ok_and(|target| target.is_file()) {
        return Ok(None);
    }
    validate_content_path(ctx, req_id, path).map(Some)
}

fn unresolved_link(req_id: &str, path: &Path, link: &Path) -> Response {
    match std::fs::metadata(link) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Response::error(
            req_id,
            "io_error",
            format!(
                "Cannot write through symlink '{}': {error}. Write to the target path instead.",
                path.display()
            ),
        ),
        _ => dangling_symlink_error(req_id, path),
    }
}

pub(crate) fn dangling_symlink_error(req_id: &str, path: &Path) -> Response {
    Response::error(
        req_id,
        "dangling_symlink",
        format!(
            "Cannot write through dangling symlink '{}'. Write to the target path instead.",
            path.display()
        ),
    )
}
