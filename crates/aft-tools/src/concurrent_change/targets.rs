use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::context::AppContext;
use crate::protocol::RawRequest;

fn strings<'a>(params: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    params
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn file(params: &Value) -> Option<&str> {
    params.get("file").and_then(Value::as_str)
}

fn local_path(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.starts_with("https://")
        && !raw.starts_with("http://")
        && !crate::commands::github_comments::is_github_resource_path(raw)
}

#[derive(Clone, Copy)]
enum Target {
    File,
    ExistingFile,
}

impl Target {
    fn identity(self, path: &Path) -> Option<PathBuf> {
        // The tool asks for a network folder later, before it reads there.
        if aft_base::network_share::outside_allowance(path) {
            return None;
        }
        crate::bounded_io::run(path, None, move |path| {
            let metadata = std::fs::metadata(&path);
            let file = match self {
                Self::File => !metadata.is_ok_and(|metadata| metadata.is_dir()),
                Self::ExistingFile => metadata.is_ok_and(|metadata| metadata.is_file()),
            };
            Ok(file.then(|| crate::policy_path::policy_path(&path)))
        })
        .ok()
        .flatten()
    }
}

pub(super) fn read_paths(req: &RawRequest, ctx: &AppContext) -> Vec<PathBuf> {
    let params = &req.params;
    let mut files = Vec::new();
    let mut add = |raw: &str, kind: Target| {
        if local_path(raw) {
            let path = ctx.resolve_relative_path(Path::new(raw));
            files.extend(kind.identity(&path));
        }
    };
    match req.command.as_str() {
        "read" => file(params)
            .into_iter()
            .for_each(|path| add(path, Target::File)),
        "outline" if params.get("files").and_then(Value::as_bool) != Some(true) => {
            for path in file(params).into_iter().chain(strings(params, "files")) {
                add(path, Target::File);
            }
        }
        "zoom" => {
            for path in file(params).into_iter().chain(
                params["targets"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(file),
            ) {
                add(path, Target::File);
            }
        }
        "grep" => match &params["path"] {
            Value::String(path) => add(path, Target::ExistingFile),
            Value::Array(paths) if paths.len() == 1 => {
                if let Some(path) = paths[0].as_str() {
                    add(path, Target::ExistingFile);
                }
            }
            _ => {}
        },
        _ => {}
    }
    files
}

// Match native commands after argument translation. A mutation handler can add
// concrete paths that it discovers while planning the changes.
pub(super) fn explicit_write_paths(req: &RawRequest, ctx: &AppContext) -> Option<HashSet<PathBuf>> {
    let params = &req.params;
    if crate::edit::wants_preview(params) {
        return None;
    }
    let mut paths = HashSet::new();
    let mut add_path = |path: PathBuf, kind: Target| {
        paths.extend(kind.identity(&path));
    };
    let mut add = |raw: &str, kind: Target| {
        if local_path(raw) {
            add_path(ctx.resolve_relative_path(Path::new(raw)), kind);
        }
    };
    match req.command.as_str() {
        "write" | "batch" | "edit_symbol" | "undo" => {
            if let Some(path) = file(params) {
                add(path, Target::File);
            }
        }
        "edit_match" => {
            if let Some(path) = file(params) {
                let kind = if params["op"] != "append"
                    && crate::commands::edit_match::is_glob_pattern(path)
                {
                    Target::ExistingFile
                } else {
                    Target::File
                };
                add(path, kind);
            }
        }
        "move_file" => {
            for path in file(params)
                .into_iter()
                .chain(params["destination"].as_str())
            {
                add(path, Target::File);
            }
        }
        "delete_file" | "restore_checkpoint" => {
            for path in file(params).into_iter().chain(strings(params, "files")) {
                add(path, Target::File);
            }
        }
        "ast_replace" if params["dry_run"].as_bool() != Some(true) => {
            for path in strings(params, "paths") {
                add(path, Target::ExistingFile);
            }
        }
        "apply_patch" => {
            use crate::patch::parser::{parse_patch, Hunk};
            for hunk in params["patch_text"]
                .as_str()
                .and_then(|patch| parse_patch(patch).ok())?
            {
                let (source, dest) = match &hunk {
                    Hunk::Add { path, .. } | Hunk::Delete { path } => (path, None),
                    Hunk::Update {
                        path, move_path, ..
                    } => (path, move_path.as_ref()),
                };
                for path in std::iter::once(source)
                    .chain(dest)
                    .filter(|path| local_path(path))
                {
                    add_path(ctx.resolve_relative_path(Path::new(path)), Target::File);
                }
            }
        }
        "hashline_edit" => {
            use crate::hashline::syntax::{parse_hashline_patch, Operation};
            let patch = parse_hashline_patch(params["patch"].as_str()?).ok()?;
            let root = ctx
                .canonical_cache_root_opt()
                .or_else(|| ctx.config().project_root.clone())?;
            for section in patch.sections {
                let destinations =
                    section
                        .operations
                        .iter()
                        .filter_map(|operation| match operation {
                            Operation::Mv(mv) => Some(mv.destination.as_str()),
                            _ => None,
                        });
                for path in std::iter::once(section.header.requested_path.as_str())
                    .chain(destinations)
                    .filter(|path| local_path(path))
                {
                    let path = crate::subc_translate::resolve_path_from_project_root(&root, path);
                    add_path(path, Target::File);
                }
            }
        }
        _ => return None,
    }
    Some(paths)
}
