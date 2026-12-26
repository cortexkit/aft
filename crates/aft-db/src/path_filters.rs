#[derive(Clone, Debug, Default)]
#[doc(hidden)]
pub struct PathFilters {
    includes: Option<GlobSet>,
    excludes: Option<GlobSet>,
    directory: Option<PathBuf>,
    file: Option<PathBuf>,
    filter_root: Option<PathBuf>,
    named_paths: Option<Arc<[NamedPath]>>,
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
        includes: build_globset(include)?,
        excludes: build_globset(exclude)?,
        directory: None,
        file: None,
        filter_root: None,
        named_paths: None,
    })
}

pub(crate) fn relative_to_root(root: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(root)
        .map(PathBuf::from)
        .unwrap_or_else(|_| path.to_path_buf())
}

impl PathFilters {
    /// Match an explicit include without opening the candidate or treating an
    /// empty include as a match. Closed paths may only be checked by name.
    #[doc(hidden)]
    pub fn matches_include_name(&self, root: &Path, path: &Path) -> bool {
        self.includes.as_ref().is_some_and(|includes| {
            let relative = relative_to_root(
                &lexical_normalize(self.filter_root.as_deref().unwrap_or(root)),
                &lexical_normalize(path),
            );
            includes.is_match(to_glob_path(&relative))
        })
    }

    /// Resolve include/exclude globs against the caller's scope, not the
    /// repository whose index supplied the candidates.
    #[doc(hidden)]
    pub fn with_filter_root(mut self, root: &Path) -> Self {
        self.filter_root = Some(root.to_path_buf());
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

    #[doc(hidden)]
    pub fn matches(&self, root: &Path, path: &Path) -> bool {
        if !self.admits_walk_entry(path, false) || !crate::task_entry::safe_task_entry(path) {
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
        // Compare normalized copies: the search root arrives non-verbatim while
        // indexed entries may carry the Windows `\\?\` form, and a raw
        // strip_prefix between the two forms fails, which read as "no match".
        let relative = to_glob_path(&relative_to_root(
            &lexical_normalize(self.filter_root.as_deref().unwrap_or(root)),
            &lexical_normalize(path),
        ));
        if self
            .includes
            .as_ref()
            .is_some_and(|includes| !includes.is_match(&relative))
        {
            return false;
        }
        if self
            .excludes
            .as_ref()
            .is_some_and(|excludes| excludes.is_match(&relative))
        {
            return false;
        }
        true
    }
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
    path.to_string_lossy().replace('\\', "/")
}
use crate::path_identity::{lexical_normalize, normalize_path};
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(any(test, feature = "test-support"))]
use crate::executor::audit::audit_record;

#[cfg(test)]
mod tests {
    use super::*;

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
