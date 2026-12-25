//! The folders and files that one `path` argument of `grep` names.

use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};

use super::{path_string, resolve_path_from_project_root, TranslateError};

/// One place that a `grep` call searches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepRoot {
    /// A file or folder that a permission check can judge like any other.
    pub path: PathBuf,
    /// For a path with a `*`: its rest from the first component on that is a
    /// pattern. Only what matches it below `path` is searched.
    pub pattern: Option<String>,
}

fn exists(path: &Path) -> bool {
    // A network folder without permission is left alone. The path goes on as
    // written, so that the tool asks for it.
    aft_base::network_share::outside_allowance(path) || path.exists()
}

/// Read one path. A component that exists under its literal name is never a
/// pattern, so a real folder called `a*b` or `[id]` stays itself.
fn grep_root(project_root: &Path, raw: &str) -> GrepRoot {
    let resolved = resolve_path_from_project_root(project_root, raw);
    if !raw.contains('*') || exists(&resolved) {
        return GrepRoot {
            path: resolved,
            pattern: None,
        };
    }
    let mut path = PathBuf::new();
    let mut pattern: Vec<String> = Vec::new();
    for component in resolved.components() {
        if pattern.is_empty() {
            let next = path.join(component);
            let globs = matches!(component, Component::Normal(name)
                if name.to_string_lossy().contains(['*', '?', '[', '{']));
            if !globs || exists(&next) {
                path = next;
                continue;
            }
        }
        pattern.push(component.as_os_str().to_string_lossy().into_owned());
    }
    GrepRoot {
        path,
        pattern: (!pattern.is_empty()).then(|| pattern.join("/")),
    }
}

/// The roots `raw` names if at least one of them exists, else `None`.
fn existing_roots(project_root: &Path, raw: &str) -> Option<Vec<GrepRoot>> {
    let whole = grep_root(project_root, raw);
    if whole.pattern.is_none() && exists(&whole.path) {
        return Some(vec![whole]);
    }

    let parts = crate::grep_executor::split_brace_aware(raw);
    if parts.len() > 1 {
        let found = parts
            .iter()
            .map(|part| existing_roots(project_root, part))
            .collect::<Vec<_>>();
        // Finding one root is not a complete search if another is missing, so
        // the missing one stays in the list and is reported.
        return found.iter().any(Option::is_some).then(|| {
            found
                .into_iter()
                .zip(&parts)
                .flat_map(|(roots, part)| {
                    roots.unwrap_or_else(|| vec![grep_root(project_root, part)])
                })
                .collect()
        });
    }

    let fragments = raw.split_whitespace().collect::<Vec<_>>();
    if fragments.len() > 1 {
        let roots = fragments
            .iter()
            .map(|fragment| grep_root(project_root, fragment))
            .collect::<Vec<_>>();
        // A path with a `*` can hold blanks itself, so blanks separate it only
        // when every fragment leads somewhere.
        let splits = if raw.contains('*') {
            roots.iter().all(|root| exists(&root.path))
        } else {
            roots.iter().any(|root| exists(&root.path))
        };
        if splits {
            return Some(roots);
        }
    }
    (whole.pattern.is_some() && exists(&whole.path)).then(|| vec![whole])
}

/// Read a `path` argument that names one place, or several with commas or
/// blanks between them, each with or without a `*`. An existing file or folder
/// of exactly this name always wins over reading the text as a list.
pub fn grep_roots(project_root: &Path, raw: &str) -> Vec<GrepRoot> {
    existing_roots(project_root, raw).unwrap_or_else(|| vec![grep_root(project_root, raw)])
}

/// Put the roots of a `path` argument into the native request: `path` holds
/// plain folders and files, and `path_patterns`, only when one has a pattern,
/// the pattern of each at the same position.
pub(super) fn insert_grep_roots(
    out: &mut Map<String, Value>,
    project_root: &Path,
    path: &Value,
) -> Result<(), TranslateError> {
    let roots = match path {
        Value::String(raw) => grep_roots(project_root, raw),
        // A host sends an array after it has separated the paths itself.
        Value::Array(paths) => paths
            .iter()
            .map(|path| Ok(grep_root(project_root, path_string(Some(path), "path")?)))
            .collect::<Result<_, TranslateError>>()?,
        _ => {
            return Err(super::invalid_request(
                "grep: 'path' must be a string or an array of strings",
            ))
        }
    };
    if roots.iter().any(|root| root.pattern.is_some()) {
        let patterns = roots
            .iter()
            .map(|root| root.pattern.clone().map_or(Value::Null, Value::String))
            .collect();
        out.insert("path_patterns".to_string(), Value::Array(patterns));
    }
    let paths = roots
        .iter()
        .map(|root| Value::String(root.path.to_string_lossy().into_owned()))
        .collect();
    out.insert("path".to_string(), Value::Array(paths));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(project: &Path, raw: &str) -> Vec<(String, Option<String>)> {
        grep_roots(project, raw)
            .into_iter()
            .map(|root| {
                let path = root.path.strip_prefix(project).unwrap_or(&root.path);
                (path.to_string_lossy().replace('\\', "/"), root.pattern)
            })
            .collect()
    }

    fn plain(paths: &[&str]) -> Vec<(String, Option<String>)> {
        paths.iter().map(|path| (path.to_string(), None)).collect()
    }

    #[test]
    fn a_path_argument_can_name_several_folders() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        for folder in ["src", "docs", "my notes", "packages/a/src", "app/[id]"] {
            std::fs::create_dir_all(project.join(folder)).unwrap();
        }
        assert_eq!(roots(project, "src"), plain(&["src"]));
        assert_eq!(roots(project, "src,docs"), plain(&["src", "docs"]));
        assert_eq!(
            roots(project, "src, my notes,missing"),
            plain(&["src", "my notes", "missing"])
        );
        assert_eq!(roots(project, "src docs"), plain(&["src", "docs"]));
        assert_eq!(roots(project, "none,nowhere"), plain(&["none,nowhere"]));

        let star = |path: &str, pattern: &str| (path.to_string(), Some(pattern.to_string()));
        assert_eq!(
            roots(project, "packages/*/src,docs"),
            [star("packages", "*/src"), ("docs".into(), None)]
        );
        assert_eq!(
            roots(project, "src/**/*.{rs,ts} docs"),
            [star("src", "**/*.{rs,ts}"), ("docs".into(), None)]
        );
        assert_eq!(roots(project, "my notes/*.md"), [star("my notes", "*.md")]);
        assert_eq!(roots(project, "app/[id]/*"), [star("app/[id]", "*")]);
    }

    #[test]
    fn a_real_folder_with_a_comma_or_a_star_in_its_name_wins() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        for folder in ["a", "b", "a,b", "ab"] {
            std::fs::create_dir(project.join(folder)).unwrap();
        }
        assert_eq!(roots(project, "a,b"), plain(&["a,b"]));
        // Windows allows no star in a name.
        #[cfg(unix)]
        {
            std::fs::create_dir(project.join("a*")).unwrap();
            assert_eq!(roots(project, "a*"), plain(&["a*"]));
            assert_eq!(roots(project, "a*,b"), plain(&["a*", "b"]));
        }
    }
}
