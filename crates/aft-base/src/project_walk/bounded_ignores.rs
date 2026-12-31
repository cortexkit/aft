use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

// Match the walker's precedence: .aftignore outranks .ignore, which outranks .gitignore.
const IGNORE_FILES: [&str; 3] = [".aftignore", ".ignore", ".gitignore"];
struct DirectoryRules {
    matchers: [Option<Gitignore>; IGNORE_FILES.len()],
    has_git: bool,
}

/// Ignore rules inside a checkout or staging folder whose parent is closed.
/// Each matcher is relative to the directory containing its ignore file.
pub struct BoundedIgnoreRules {
    boundary: PathBuf,
    resolved_boundary: PathBuf,
    directories: Mutex<HashMap<PathBuf, DirectoryRules>>,
}

impl BoundedIgnoreRules {
    pub fn for_root(root: &Path) -> Option<Self> {
        crate::project_content::cortexkit_ignore_boundary(root).map(Self::with_boundary)
    }

    fn with_boundary(boundary: PathBuf) -> Self {
        Self {
            resolved_boundary: crate::policy_path::policy_path(&boundary),
            boundary,
            directories: Mutex::default(),
        }
    }

    /// An explicitly named ignored directory overrides rules above it, even
    /// if those rules would otherwise be readable.
    pub fn discard_parents(&mut self, root: &Path) {
        #[cfg(windows)]
        let root = &crate::windows_path::normalize_windows_path(root);
        self.resolved_boundary = crate::policy_path::policy_path(root);
        self.boundary = root.to_path_buf();
    }

    pub fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        self.matches(path, is_dir, false)
    }

    pub fn is_ignored_target(&self, path: &Path, is_dir: bool) -> bool {
        self.matches(path, is_dir, true)
    }

    fn matches(&self, path: &Path, is_dir: bool, include_parent_matches: bool) -> bool {
        #[cfg(windows)]
        let path = &crate::windows_path::normalize_windows_path(path);
        let Some(parent) = path.parent() else {
            return false;
        };
        if !parent.starts_with(&self.boundary) {
            return false;
        }
        let mut directories = self
            .directories
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        for (kind, name) in IGNORE_FILES.iter().enumerate() {
            for directory in parent
                .ancestors()
                .take_while(|dir| dir.starts_with(&self.boundary))
            {
                let rules = directories
                    .entry(directory.to_path_buf())
                    .or_insert_with(|| DirectoryRules {
                        matchers: IGNORE_FILES.map(|name| self.load(directory, name)),
                        // A .git directory or file both mark a repository root.
                        has_git: directory.join(".git").symlink_metadata().is_ok(),
                    });
                if let Some(rule) = &rules.matchers[kind] {
                    let hit = if include_parent_matches {
                        rule.matched_path_or_any_parents(path, is_dir)
                    } else {
                        rule.matched(path, is_dir)
                    };
                    if !hit.is_none() {
                        return hit.is_ignore();
                    }
                }
                if *name == ".gitignore" && rules.has_git {
                    break;
                }
            }
        }
        false
    }

    fn load(&self, directory: &Path, name: &str) -> Option<Gitignore> {
        let file = directory.join(name);
        // Do not follow a link at an ignore file or read outside the carve-out
        // through a redirected directory. Check before opening the file.
        if !file
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && crate::cloud_files::content_is_local(&file, &meta))
        {
            return None;
        }
        let file = crate::policy_path::policy_path(&file);
        // Match ignore rules using the walk's spelling, but compare the file
        // and the boundary after resolving both through the filesystem.
        if !file.starts_with(&self.resolved_boundary)
            || crate::project_content::is_cortexkit_data_outside_carveouts(&file)
        {
            return None;
        }
        // An ignore file can be a hard link to a live SQLite database or its
        // WAL, shared memory, or journal. Check its identity before opening it.
        if crate::live_db_files::is_live_sqlite_file(&file) {
            return None;
        }
        let mut builder = GitignoreBuilder::new(directory);
        let _ = builder.add(file);
        builder.build().ok().filter(|rules| !rules.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn bounded_ignores_refuse_hard_links_to_live_sqlite_files() {
        use crate::live_db_files::{note_close, note_open};
        use std::fs;

        let fixture = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(fixture.path());
        let staging = root.join("staging");
        fs::create_dir(&staging).unwrap();
        let db = root.join("live.db");
        let wal = root.join("live.db-wal");

        // Register parseable fixtures so an accidental open is observable as
        // a matcher, without risking a real SQLite connection's locks.
        fs::write(&db, "hidden.rs\n").unwrap();
        let key = note_open(&db, "ignore-rule test");
        struct Registration(PathBuf);
        impl Drop for Registration {
            fn drop(&mut self) {
                note_close(&self.0, "ignore-rule test");
            }
        }
        let _registration = Registration(key);
        // The WAL can appear after the connection is registered.
        fs::write(&wal, "hidden.rs\n").unwrap();
        fs::hard_link(&db, staging.join(".gitignore")).unwrap();
        fs::hard_link(&wal, staging.join(".aftignore")).unwrap();

        let rules = BoundedIgnoreRules::with_boundary(staging.clone());
        for name in [".gitignore", ".aftignore"] {
            assert!(rules.load(&staging, name).is_none(), "opened {name}");
        }
    }

    #[test]
    fn bounded_ignores_apply_local_precedence_and_stop_at_the_boundary() {
        let fixture = tempfile::tempdir().unwrap();
        let top = crate::policy_path::policy_path(fixture.path());
        let checkout = top.join("checkout");
        let src = checkout.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(top.join(".gitignore"), "*.rs\n").unwrap();
        std::fs::write(
            checkout.join(".gitignore"),
            "/src/hidden.rs\n/src/restored.rs\n",
        )
        .unwrap();
        std::fs::write(src.join(".gitignore"), "!restored.rs\n").unwrap();
        // Walk entries may carry the Windows `\\?\` prefix.
        let src = src.canonicalize().unwrap();
        let rules = BoundedIgnoreRules::with_boundary(checkout);
        assert!(rules.is_ignored(&src.join("hidden.rs"), false));
        assert!(!rules.is_ignored(&src.join("restored.rs"), false));
        assert!(!rules.is_ignored(&src.join("visible.rs"), false));
        assert!(!rules.directories.lock().unwrap().contains_key(&top));
    }
}
