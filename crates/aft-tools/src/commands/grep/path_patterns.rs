//! A `grep` path with a `*`: its folder is searched, its pattern narrows it.
//!
//! The request's `path` array holds plain folders and files, so each passes
//! the same permission check as a single one. `path_patterns` holds, at the
//! same position, what a path named below its folder.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::grep_executor::GrepScope;
use crate::search_index::{NamedPath, PathFilters};

/// Admit only files that one of the request's paths names. Without a pattern
/// in the request the folders alone decide, and `filters` stays as it is.
///
/// The scope drops a folder that lies in another one of the call. Every path
/// therefore counts below whichever folder is left, or `packages/*/src` would
/// lose `packages/app/docs` that was named beside it.
pub(super) fn narrow(
    params: &Value,
    scope: &GrepScope,
    filters: PathFilters,
) -> Result<PathFilters, String> {
    let Some(named) = collect(params, scope, |pattern| vec![pattern.map(str::to_owned)])? else {
        return Ok(filters);
    };
    Ok(filters.with_named_paths(named))
}

pub(super) fn pictures(params: &Value, scope: &GrepScope) -> (Option<PathFilters>, bool) {
    let only = params["path_patterns"].as_array().is_some_and(|patterns| {
        !patterns.is_empty()
            && patterns.iter().all(|pattern| {
                pattern.as_str().is_some_and(|glob| {
                    super::expand_braces(glob)
                        .iter()
                        .all(|glob| super::documents::picture_glob(glob))
                })
            })
    });
    let paths = collect(params, scope, |pattern| {
        pattern
            .into_iter()
            .flat_map(super::expand_braces)
            .filter(|glob| super::documents::picture_glob(glob))
            .map(Some)
            .collect()
    });
    (
        paths
            .ok()
            .flatten()
            .filter(|paths| !paths.is_empty())
            .map(|paths| PathFilters::default().with_named_paths(paths)),
        only,
    )
}

fn collect(
    params: &Value,
    scope: &GrepScope,
    select: impl Fn(Option<&str>) -> Vec<Option<String>>,
) -> Result<Option<Vec<NamedPath>>, String> {
    let (Some(paths), Some(patterns)) = (
        params["path"].as_array(),
        params["path_patterns"].as_array(),
    ) else {
        return Ok(None);
    };
    let roots = scope
        .roots
        .iter()
        .map(|root| (&root.search_root, resolved(&root.search_root)))
        .collect::<Vec<_>>();
    let mut named = Vec::new();
    for (path, pattern) in paths.iter().zip(patterns) {
        let Some(path) = path.as_str() else { continue };
        let own = resolved(Path::new(path));
        let folder = roots.iter().find_map(|(root, resolved)| {
            let below = own.strip_prefix(resolved).ok()?;
            Some(root.join(below))
        });
        let folder = folder.unwrap_or(own);
        for selected in select(pattern.as_str()) {
            named.push(NamedPath::new(&folder, selected.as_deref())?);
        }
    }
    Ok(Some(named))
}

fn resolved(path: &Path) -> PathBuf {
    crate::bounded_io::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::protocol::{RawRequest, Response};

    fn grep(project: &std::path::Path, arguments: serde_json::Value) -> Response {
        let ctx = crate::test_context(
            Box::new(crate::language::StubProvider),
            crate::config::Config {
                project_root: Some(project.to_path_buf()),
                ..Default::default()
            },
        );
        let native = crate::subc_translate::subc_translate_owned("grep", arguments, project)
            .expect("grep arguments translate");
        let mut request = native.args;
        request.insert("id".into(), json!("patterns"));
        request.insert("command".into(), json!(native.command));
        let request: RawRequest = serde_json::from_value(request.into()).unwrap();
        super::super::handle_grep(&request, &ctx)
    }

    fn files(project: &std::path::Path, path: &str) -> Vec<String> {
        let response = grep(project, json!({"pattern":"needle", "path":path}));
        assert!(response.success, "{path}: {response:?}");
        let mut files = response.data["counted_files"]
            .as_array()
            .into_iter()
            .flatten()
            .chain(response.data["matches"].as_array().into_iter().flatten())
            .map(|row| {
                let file = std::path::Path::new(row["file"].as_str().unwrap());
                let file = file.strip_prefix(project).unwrap_or(file);
                file.to_string_lossy().replace('\\', "/")
            })
            .collect::<Vec<_>>();
        files.sort();
        files.dedup();
        files
    }

    #[test]
    fn grep_searches_every_folder_that_its_path_names() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().canonicalize().unwrap();
        for file in [
            "packages/a/src/one.rs",
            "packages/a/docs/two.rs",
            "packages/b/src/deep/three.rs",
            "packages/b/other.rs",
            "docs/four.rs",
            "docs/five.md",
        ] {
            let file = project.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "a needle\n").unwrap();
        }
        assert_eq!(
            files(&project, "docs,packages/a/src"),
            ["docs/five.md", "docs/four.rs", "packages/a/src/one.rs"]
        );
        assert_eq!(
            files(&project, "packages/*/src"),
            ["packages/a/src/one.rs", "packages/b/src/deep/three.rs"]
        );
        // The searched folder `packages` holds `packages/a/docs` as well.
        assert_eq!(
            files(&project, "packages/*/src,packages/a/docs,docs/*.md"),
            [
                "docs/five.md",
                "packages/a/docs/two.rs",
                "packages/a/src/one.rs",
                "packages/b/src/deep/three.rs"
            ]
        );
        assert_eq!(files(&project, "docs/**/*.rs"), ["docs/four.rs"]);
        assert_eq!(files(&project, "packages/*/nothing"), [""; 0]);
    }

    #[test]
    fn a_pattern_with_lookaround_gets_advice_that_works() {
        let temp = tempfile::tempdir().unwrap();
        let response = grep(temp.path(), json!({"pattern":"(?<=a)b"}));
        assert_eq!(response.data["code"], "invalid_pattern");
        assert_eq!(
            response.data["message"],
            "AFT's search doesn't support lookaround. Rewrite the pattern without it."
        );
    }
}
