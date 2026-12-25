//! Reading the whole text of a tool result that a runner cut for its model.

use std::path::Path;

use crate::context::{AppContext, OpenSavedOutput};
use crate::protocol::{RawRequest, Response};

/// Read the file that `req` names if a runner saved it for the calling
/// session. `None` for every other path.
///
/// The reply carries no hashline tags: a tag offers the lines for an edit, and
/// nothing can edit this file.
pub(super) fn read(req: &RawRequest, ctx: &AppContext) -> Option<Response> {
    let file = req.params.get("file")?.as_str()?;
    let saved = match ctx.open_saved_output(&req.id, Path::new(file))? {
        Ok(saved) => saved,
        Err(refusal) => return Some(refusal),
    };
    let response = super::handle_read_file(req, ctx, saved.path(), false, &mut None);
    if response.data["code"] == "not_found" {
        return Some(OpenSavedOutput::gone(&req.id));
    }
    Some(response)
}
