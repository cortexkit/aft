use std::path::{Path, PathBuf};

use serde_json::json;
use subc_protocol::ErrorBody;

use super::RouteChannel;
use crate::path_identity::ProjectRootId;

fn normalized_scope_workdir(workdir: &Path) -> Option<PathBuf> {
    let mut ancestor = workdir;
    let mut missing = Vec::new();
    loop {
        match ProjectRootId::from_path(ancestor) {
            Ok(root) => {
                let mut normalized = root.into_path_buf();
                for component in missing.iter().rev() {
                    normalized.push(component);
                }
                return Some(normalized);
            }
            Err(crate::path_identity::IdentityError::NonExistentPath { .. }) => {
                missing.push(ancestor.file_name()?.to_os_string());
                ancestor = ancestor.parent()?;
            }
            Err(_) => return None,
        }
    }
}

pub(super) fn resolve_project_folder(
    folder: Option<&Path>,
) -> Result<Option<PathBuf>, &'static str> {
    match folder {
        Some(root) if root.as_os_str() == "/" => Ok(None),
        Some(root) if root.is_absolute() => {
            let normalized = normalized_scope_workdir(root).unwrap_or_else(|| root.to_path_buf());
            // The daemon uses / when an opener has no project. Aliases of that
            // sentinel must not accidentally configure or index the filesystem.
            Ok((normalized.as_os_str() != "/").then_some(normalized))
        }
        Some(_) => Err(PROJECT_REQUIRED),
        None => Ok(None),
    }
}

pub(super) const PROJECT_REQUIRED: &str =
    "This connection has no project folder, so AFT cannot run project tools on it.";
pub(super) const PROJECT_REQUIRED_CODE: &str = "project_required";

pub(super) fn project_folder_refusal(
    code: &str,
    workdir: Option<&str>,
    route: RouteChannel,
    corr: u64,
) -> ErrorBody {
    let cause = if code == "invalid_workdir" {
        "invalid_workdir"
    } else if workdir.is_some() {
        "filesystem_root"
    } else {
        "project_folder_missing"
    };
    let detail = json!({
        "cause": cause,
        "source": if workdir.is_some() { "scope_workdir" } else { "none" },
        "folder": workdir,
        "requirement": "absolute_non_root_project_directory",
    });
    crate::slog_warn!(
        "subc project folder refused: code={} route={} corr={} detail={}",
        code,
        route,
        corr,
        detail,
    );
    ErrorBody::new(code, PROJECT_REQUIRED).with_detail(detail)
}
