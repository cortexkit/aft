use std::path::Path;

use crate::commands::document::{self, Input, Mode, Summary};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

pub(super) fn document_outline(
    req: &RawRequest,
    ctx: &AppContext,
    input: Input,
    path: &Path,
    file: &str,
) -> Response {
    let root = crate::root_cache::cache_root(&ctx.config());
    let text = match input
        .resolve(&root, Mode::Read(document::deadline()))
        .into_text(&req.id, "outline")
    {
        Ok(text) => text,
        Err(response) => return response,
    };
    let mut result = document::outline(&text, file, path);
    if super::is_http_url(file) {
        result["content_files"] = serde_json::json!([]);
    }
    Response::success(&req.id, result)
}

pub(super) fn document_outline_row(
    req: &RawRequest,
    ctx: &AppContext,
    input: Input,
    path: &Path,
    label: &str,
    discovered: bool,
) -> (String, bool) {
    if discovered {
        let root = crate::root_cache::cache_root(&ctx.config());
        let summary = Summary::from_outcome(input.format, input.resolve(&root, Mode::Known));
        let title = summary
            .title
            .as_ref()
            .map(|title| format!(" · {title}"))
            .unwrap_or_default();
        return (format!("{label}  {}{title}", summary.label()), false);
    }
    let response = document_outline(req, ctx, input, path, label);
    let text = response.data["text"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "{label}\n{}",
                response.data["message"].as_str().unwrap_or_default()
            )
        });
    (text, response.data["complete"] != true)
}
