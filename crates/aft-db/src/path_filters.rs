#[derive(Clone, Debug, Default)]
#[doc(hidden)]
pub struct PathFilters {
    includes: Option<Arc<GlobSet>>,
    excludes: Option<Arc<GlobSet>>,
    walk_globs: WalkGlobs,
    directory: Option<PathBuf>,
    file: Option<PathBuf>,
    filter_root: Option<PathBuf>,
    secondary_filter_root: Option<PathBuf>,
    named_paths: Option<Arc<[NamedPath]>>,
    excluded_files: Option<Arc<HashSet<PathBuf>>>,
}

/// A path that a search request names: everything below `folder`, or only
/// what matches `pattern` there.
#[derive(Clone, Debug)]
#[doc(hidden)]
pub struct NamedPath {
    folder: PathBuf,
    pattern: Option<GlobSet>,
}

impl NamedPath {
    /// `pattern` is relative to `folder`. It names files, or folders with all
    /// they hold; a `*` stays within one path component and a `**` doesn't.
    #[doc(hidden)]
    pub fn new(folder: &Path, pattern: Option<&str>) -> Result<Self, String> {
        let pattern = pattern
            .map(|pattern| {
                let mut globs = GlobSetBuilder::new();
                for glob in [pattern.to_string(), format!("{pattern}/**")] {
                    let glob = GlobBuilder::new(&glob).literal_separator(true).build();
                    globs.add(glob.map_err(|error| error.to_string())?);
                }
                globs.build().map_err(|error| error.to_string())
            })
            .transpose()?;
        Ok(Self {
            folder: normalize_path(folder),
            pattern,
        })
    }

    fn holds(&self, path: &Path) -> bool {
        path.strip_prefix(&self.folder).is_ok_and(|below| {
            self.pattern
                .as_ref()
                .is_none_or(|pattern| pattern.is_match(to_glob_path(below)))
        })
    }
}

#[doc(hidden)]
pub fn build_path_filters(include: &[String], exclude: &[String]) -> Result<PathFilters, String> {
    Ok(PathFilters {
        includes: build_globset(include)?.map(Arc::new),
        excludes: build_globset(exclude)?.map(Arc::new),
        walk_globs: WalkGlobs::new(include, exclude),
        ..PathFilters::default()
    })
}

impl PathFilters {
    /// Match an explicit include without opening the candidate or treating an
    /// empty include as a match. Closed paths may only be checked by name.
    #[doc(hidden)]
    pub fn matches_include_name(&self, root: &Path, path: &Path) -> bool {
        self.includes
            .as_deref()
            .is_some_and(|includes| self.matches_globs(root, path, Some(includes), None))
    }

    /// Resolve include/exclude globs against the caller's scope, not the
    /// repository whose index supplied the candidates.
    #[doc(hidden)]
    pub fn with_filter_root(mut self, root: &Path) -> Self {
        self.filter_root = Some(normalize_path(root));
        self
    }

    /// Also interpret includes and excludes relative to a second base.
    #[doc(hidden)]
    pub fn with_secondary_filter_root(mut self, root: &Path) -> Self {
        self.secondary_filter_root = Some(normalize_path(root));
        self
    }

    pub(crate) fn has_secondary_filter_root(&self) -> bool {
        self.secondary_filter_root.is_some()
    }

    /// For searches already matching below the requested path, add the
    /// project-relative form only when the request starts inside the project.
    #[doc(hidden)]
    pub fn with_project_relative_patterns(mut self, project: &Path, search: &Path) -> Self {
        let project = normalize_path(project);
        let search = normalize_path(search);
        if search != project && search.starts_with(&project) {
            self.secondary_filter_root = Some(project);
        }
        self
    }

    #[doc(hidden)]
    pub fn with_directory(mut self, directory: Option<&Path>) -> Self {
        self.directory = directory.map(normalize_path);
        self
    }

    #[doc(hidden)]
    pub fn with_file(mut self, file: &Path) -> Self {
        self.file = Some(normalize_path(file));
        self
    }

    /// Admit only files that one of `paths` names.
    #[doc(hidden)]
    pub fn with_named_paths(mut self, paths: Vec<NamedPath>) -> Self {
        self.named_paths = Some(paths.into());
        self
    }

    /// Leave these files to the document reader rather than searching their
    /// container bytes as text.
    #[doc(hidden)]
    pub fn without_files(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.excluded_files = Some(Arc::new(
            paths
                .into_iter()
                .map(|path| normalize_path(&path))
                .collect(),
        ));
        self
    }

    /// Keep ancestors of the selected folder so a project-root walk can
    /// reach it, but never admit files from those ancestors.
    #[doc(hidden)]
    pub fn admits_walk_entry(&self, path: &Path, is_dir: bool) -> bool {
        if let Some(file) = &self.file {
            let path = normalize_path(path);
            let included = if is_dir {
                file.starts_with(&path)
            } else {
                &path == file
            };
            if !included {
                return false;
            }
        }
        self.directory.as_ref().is_none_or(|directory| {
            // A Windows walk from a canonical root can return verbatim paths
            // even though the selected folder has an ordinary drive prefix.
            let path = normalize_path(path);
            path.starts_with(directory) || (is_dir && directory.starts_with(&path))
        })
    }

    /// Keep a directory only if its descendants could pass the glob filters.
    /// Semantic search candidate walks and whole-scope counts stay unpruned.
    #[doc(hidden)]
    pub fn fallback_walk_directory_filter(
        &self,
        root: &Path,
    ) -> Option<impl Fn(&Path) -> bool + use<>> {
        let globs = self.walk_globs.clone();
        if globs.include_prefixes.is_empty() && globs.subtree_excludes.is_empty() {
            return None;
        }
        let root = self
            .filter_root
            .clone()
            .unwrap_or_else(|| normalize_path(root));
        let other = self
            .secondary_filter_root
            .clone()
            .filter(|other| other != &root);
        Some(move |path: &Path| {
            let path = normalize_path(path);
            let primary = globs.directory_match(&root, &path);
            let secondary = other.as_ref().and_then(|other| {
                // Unlike the primary form, the second is only matched for paths below its root.
                (path.starts_with(other) || other.starts_with(&path))
                    .then(|| globs.directory_match(other, &path))
            });
            !primary.excluded
                && !secondary.is_some_and(|form| form.excluded)
                && (primary.could_include || secondary.is_some_and(|form| form.could_include))
        })
    }

    #[doc(hidden)]
    pub fn matches(&self, root: &Path, path: &Path) -> bool {
        if !self.admits_walk_entry(path, false) || !crate::task_entry::safe_task_entry(path) {
            return false;
        }
        if self
            .excluded_files
            .as_ref()
            .is_some_and(|files| files.contains(&normalize_path(path)))
        {
            return false;
        }
        if let Some(named) = &self.named_paths {
            let path = normalize_path(path);
            if !named.iter().any(|named| named.holds(&path)) {
                return false;
            }
        }
        if self.includes.is_none() && self.excludes.is_none() {
            return true;
        }
        #[cfg(any(test, feature = "test-support"))]
        audit_record(|work| work.filter_keys += 1);
        self.matches_globs(
            root,
            path,
            self.includes.as_deref(),
            self.excludes.as_deref(),
        )
    }

    fn matches_globs(
        &self,
        root: &Path,
        path: &Path,
        includes: Option<&GlobSet>,
        excludes: Option<&GlobSet>,
    ) -> bool {
        // Normalize both sides before strip_prefix: indexed Windows paths
        // may carry a verbatim drive prefix that the input path does not.
        let path = normalize_path(path);
        let root = self
            .filter_root
            .as_deref()
            .map_or_else(|| Cow::Owned(normalize_path(root)), Cow::Borrowed);
        let relative = glob_path(path.strip_prefix(&*root).unwrap_or(&path));
        if excludes.is_some_and(|set| set.is_match(&*relative)) {
            return false;
        }
        let included = includes.is_none_or(|set| set.is_match(&*relative));
        if included && excludes.is_none() {
            return true;
        }
        let Some(other) = self
            .secondary_filter_root
            .as_deref()
            .filter(|other| *other != &*root)
        else {
            return included;
        };
        let Ok(below) = path.strip_prefix(other) else {
            return included;
        };
        let relative = glob_path(below);
        (included || includes.is_some_and(|set| set.is_match(&*relative)))
            && !excludes.is_some_and(|set| set.is_match(&*relative))
    }
}

#[derive(Clone, Debug, Default)]
struct WalkGlobs {
    include_prefixes: Arc<[String]>,
    subtree_excludes: Arc<[SubtreeExclude]>,
}

#[derive(Debug)]
struct SubtreeExclude {
    directory: String,
    any_depth: bool,
}

#[derive(Clone, Copy)]
struct DirectoryMatch {
    could_include: bool,
    excluded: bool,
}

impl WalkGlobs {
    fn new(includes: &[String], excludes: &[String]) -> Self {
        Self {
            // A single positive pattern without a literal start can reach any directory.
            include_prefixes: includes
                .iter()
                .map(|pattern| {
                    let literal = literal_glob_start(pattern);
                    (!literal.is_empty()).then(|| literal.to_owned())
                })
                .collect::<Option<Vec<_>>>()
                .unwrap_or_default()
                .into(),
            subtree_excludes: excludes
                .iter()
                .filter_map(|pattern| {
                    let directory = pattern.strip_suffix("/**")?;
                    let (directory, any_depth) = directory
                        .strip_prefix("**/")
                        .map_or((directory, false), |dir| (dir, true));
                    (!directory.is_empty() && literal_glob_start(directory) == directory).then(
                        || SubtreeExclude {
                            directory: directory.to_owned(),
                            any_depth,
                        },
                    )
                })
                .collect(),
        }
    }

    fn directory_match(&self, root: &Path, path: &Path) -> DirectoryMatch {
        if root.starts_with(path) {
            // Descendants can have an empty prefix relative to this root, or
            // can fall outside it and be matched using their full path.
            return DirectoryMatch {
                could_include: true,
                excluded: false,
            };
        }
        let directory = glob_path(path.strip_prefix(root).unwrap_or(path));
        let could_include = self.include_prefixes.is_empty()
            || self.include_prefixes.iter().any(|prefix| {
                // Compare the literal with `directory/` in both directions. The
                // default globset `*` can cross `/`, so nothing after it is fixed.
                directory.starts_with(prefix)
                    || prefix
                        .strip_prefix(directory.as_ref())
                        .is_some_and(|rest| rest.starts_with('/'))
            });
        let excluded = self.subtree_excludes.iter().any(|exclude| {
            if exclude.any_depth {
                directory
                    .match_indices(&exclude.directory)
                    .any(|(start, name)| {
                        (start == 0 || directory.as_bytes()[start - 1] == b'/')
                            && directory
                                .as_bytes()
                                .get(start + name.len())
                                .is_none_or(|&byte| byte == b'/')
                    })
            } else {
                directory
                    .strip_prefix(&exclude.directory)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            }
        });
        DirectoryMatch {
            could_include,
            excluded,
        }
    }
}

fn literal_glob_start(pattern: &str) -> &str {
    // On Windows a backslash can separate components; elsewhere it can escape
    // a metacharacter. In either case use only what precedes it.
    pattern
        .split(['*', '?', '[', '{', '\\'])
        .next()
        .unwrap_or_default()
}

fn build_globset(patterns: &[String]) -> Result<Option<GlobSet>, String> {
    if patterns.is_empty() {
        return Ok(None);
    }

    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern).map_err(|error| error.to_string())?;
        builder.add(glob);
    }
    builder.build().map(Some).map_err(|error| error.to_string())
}

#[doc(hidden)]
pub fn to_glob_path(path: &Path) -> String {
    glob_path(path).into_owned()
}

fn glob_path(path: &Path) -> Cow<'_, str> {
    let text = path.to_string_lossy();
    if text.contains('\\') {
        Cow::Owned(text.replace('\\', "/"))
    } else {
        text
    }
}
use crate::path_identity::normalize_path;
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(any(test, feature = "test-support"))]
use crate::executor::audit::audit_record;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_path_patterns_exclude_even_when_the_other_form_includes() {
        let project = Path::new("project");
        let folder = project.join("notes");
        let filters = build_path_filters(
            &["private/**".into(), "notes/open.ts".into()],
            &["notes/private/**".into()],
        )
        .unwrap()
        .with_secondary_filter_root(project);
        assert!(filters.matches(&folder, &folder.join("open.ts")));
        assert!(filters.matches_include_name(&folder, &folder.join("private/a.ts")));
        assert!(!filters.matches(&folder, &folder.join("private/a.ts")));
        assert!(!filters.matches(&folder, &folder.join("other.ts")));
    }

    #[test]
    fn single_file_filter_admits_walk_ancestors_but_not_other_results() {
        let parent = Path::new("project/folder");
        let file = parent.join("target.ts");
        let filter = PathFilters::default().with_file(&file);
        assert!(filter.admits_walk_entry(parent, true));
        assert!(filter.admits_walk_entry(&file, false));
        assert!(!filter.admits_walk_entry(parent, false));
        assert!(!filter.admits_walk_entry(&parent.join("other.ts"), false));
        assert!(!filter.admits_walk_entry(&file.join("old-descendant.ts"), false));
    }
}
