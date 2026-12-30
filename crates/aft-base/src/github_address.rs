//! GitHub resource spellings must not be interpreted as filesystem paths.

use crate::protocol::Response;

pub fn is_github_resource_path(path: &str) -> bool {
    path.starts_with("issue://") || path.starts_with("pr://")
}

/// Error code for a GitHub address handed to a tool that only works on files.
pub const GITHUB_RESOURCE_NOT_FILE: &str = "github_resource_not_file";

/// Refusal text for a GitHub address (`issue://…`, `pr://…`) given to a tool
/// that can only touch local files. Such a spelling must never be resolved
/// into a project path: joined onto the root it becomes `<root>/issue:/N` and
/// a file or directory would be created there instead of a comment.
pub fn github_resource_not_file_message(_operation: &str, _path: &str) -> String {
    use crate::tool_gate::reply_tool_available;
    let hint = match (reply_tool_available("write"), reply_tool_available("edit")) {
        (true, true) => " To post a GitHub comment, use `write`; to edit a comment, use `edit` with one find/replace entry on the comment address.",
        (true, false) => " To post a GitHub comment, use `write`.",
        (false, true) => " To edit a comment, use `edit` with one find/replace entry on the comment address.",
        (false, false) => "",
    };
    format!("Nothing changed: this tool requires a local file.{hint} If comment writes are unavailable, ask the person to enable them and reconnect the session.")
}

/// Returns an error response when `path` is a GitHub address. Mutating
/// handlers call this before resolving a path so the address can never become
/// a file on disk.
pub fn reject_github_resource_path(
    req_id: &str,
    operation: &str,
    path: &str,
) -> Result<(), Response> {
    if is_github_resource_path(path) {
        return Err(Response::error(
            req_id,
            GITHUB_RESOURCE_NOT_FILE,
            github_resource_not_file_message(operation, path),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_prefixes_keep_the_same_filesystem_refusal() {
        for address in ["issue://7", "pr://owner/repo/8/comments/2", "issue://"] {
            let refusal = reject_github_resource_path("request", "file operation", address)
                .expect_err("GitHub prefixes are not local files");
            assert!(!refusal.success);
            assert_eq!(refusal.data["code"], "github_resource_not_file");
        }
        for path in ["issue:/7", "pr/8", "ISSUE://7", "src/pr.rs"] {
            assert!(reject_github_resource_path("request", "file operation", path).is_ok());
        }
    }
}
