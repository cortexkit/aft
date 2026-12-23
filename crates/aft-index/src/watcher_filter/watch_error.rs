//! Watch errors that concern single folders and not the whole watcher.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// Folders one watcher names in its warnings. A project can hold very many
/// folders that AFT cannot open.
const WARNING_LIMIT: usize = 8;

/// Whether the watcher can go on without the folders `error` names: each one
/// is below `root`, and the system refused to open it or no longer finds it.
/// Every other error, such as the limit on watches, concerns all folders.
pub(crate) fn is_local(error: &notify::Error, root: &Path) -> bool {
    let one_folder = match &error.kind {
        notify::ErrorKind::PathNotFound => true,
        notify::ErrorKind::Io(error) => matches!(
            error.kind(),
            ErrorKind::PermissionDenied | ErrorKind::NotFound
        ),
        _ => false,
    };
    one_folder
        && !error.paths.is_empty()
        && error.paths.iter().all(|path| {
            path.strip_prefix(root).is_ok_and(|relative| {
                !relative.as_os_str().is_empty()
                    && relative
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
            })
        })
}

/// The folders already named in a warning.
#[derive(Default)]
pub(super) struct Warnings(BTreeSet<PathBuf>);

impl Warnings {
    pub(super) fn report(&mut self, root: &Path, error: &notify::Error) {
        for path in &error.paths {
            if self.0.len() < WARNING_LIMIT && self.0.insert(path.clone()) {
                crate::slog_warn!(
                    "watcher skips {} under {}: {:?}",
                    path.display(),
                    root.display(),
                    error.kind
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warnings_name_each_folder_once_and_stop_at_the_limit() {
        let root = Path::new("project");
        let mut warnings = Warnings::default();
        let missing = |i: usize| notify::Error::path_not_found().add_path(root.join(i.to_string()));
        warnings.report(root, &missing(0));
        warnings.report(root, &missing(0));
        assert_eq!(warnings.0.len(), 1);
        for i in 1..=WARNING_LIMIT {
            warnings.report(root, &missing(i));
        }
        assert_eq!(warnings.0.len(), WARNING_LIMIT);
    }
}
