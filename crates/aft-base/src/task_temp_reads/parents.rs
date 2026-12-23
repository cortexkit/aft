//! The folder that holds every task's private temp folder, and its name.
//!
//! On Linux and macOS it sits directly in the temp folder that all accounts on
//! the computer share, so its name carries the account's user id: with one name
//! for everybody, the account that ran a command first owned the folder and
//! every other account's commands failed. It stays that close to the root
//! because Unix sockets are made below it and macOS limits their paths to 104
//! bytes, which a per-user temp folder there would mostly use up.
//!
//! Earlier versions used the same name for everybody. A command they started can
//! outlive the upgrade with its `TMPDIR` in that folder, so AFT keeps recognizing
//! it while this account owns it, makes nothing new in it, and removes it once it
//! is empty. The same name owned by another account means nothing to this one.
//!
//! Windows gives each account its own temp folder, so the plain name is enough.

use std::path::{Path, PathBuf};

/// The whole folder name on Windows and in earlier versions; the user id
/// follows it on Linux and macOS.
const PARENT_NAME: &str = "aft-w";

#[cfg(target_os = "macos")]
const SHARED_TEMP: &str = "/private/tmp";
#[cfg(all(unix, not(target_os = "macos")))]
const SHARED_TEMP: &str = "/tmp";

/// Who owns the folder at a path, given the metadata read from it.
#[cfg(unix)]
pub type OwnerOf = fn(&Path, &std::fs::Metadata) -> u32;

/// One account's scratch parents below one shared temp folder.
#[cfg(unix)]
#[derive(Clone, Debug)]
pub struct ScratchParents {
    shared: PathBuf,
    uid: u32,
    owner_of: OwnerOf,
}

#[cfg(unix)]
impl ScratchParents {
    /// This process's scratch parents below `shared`.
    pub fn below(shared: &Path) -> Self {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        Self::for_account(shared, uid, |_, metadata| metadata.uid())
    }

    /// Scratch parents of the account `uid`. An ordinary test cannot create
    /// folders that belong to another account, so tests pass the user id and an
    /// `owner_of` that reports a chosen folder as foreign.
    #[doc(hidden)]
    pub fn for_account(shared: &Path, uid: u32, owner_of: OwnerOf) -> Self {
        Self {
            shared: shared.to_owned(),
            uid,
            owner_of,
        }
    }

    pub fn uid(&self) -> u32 {
        self.uid
    }

    pub fn owner_of(&self, path: &Path, metadata: &std::fs::Metadata) -> u32 {
        (self.owner_of)(path, metadata)
    }

    /// The parent for new task temp folders. It need not exist yet.
    pub fn current(&self) -> PathBuf {
        self.shared.join(format!("{PARENT_NAME}-{}", self.uid))
    }

    /// The parent earlier versions used, while it is a real folder that this
    /// account owns. A link or another account's folder counts as absent.
    pub fn previous(&self) -> Option<PathBuf> {
        let path = self.shared.join(PARENT_NAME);
        let metadata = std::fs::symlink_metadata(&path).ok()?;
        (metadata.is_dir() && self.owner_of(&path, &metadata) == self.uid).then_some(path)
    }

    /// Every parent whose contents are this account's scratch.
    pub fn all(&self) -> Vec<PathBuf> {
        std::iter::once(self.current())
            .chain(self.previous())
            .collect()
    }

    /// Whether `path` is a task's temp folder: directly in a scratch parent, or
    /// inside a provider layout below one.
    pub fn is_task_dir(&self, path: &Path) -> bool {
        // Decide by name first. This runs for every ancestor of every path AFT
        // reads, and only a matching name is worth asking the filesystem about.
        if !has_task_name(path) {
            return false;
        }
        let Some(mut parent) = path.parent() else {
            return false;
        };
        if has_task_name(parent) {
            let Some(providers) = parent
                .parent()
                .filter(|path| path.file_name() == Some(PROVIDERS.as_ref()))
            else {
                return false;
            };
            let Some(root) = providers.parent() else {
                return false;
            };
            parent = root;
        }
        parent.parent() == Some(self.shared.as_path())
            && (parent == self.current() || self.previous().is_some_and(|path| parent == path))
    }
}

#[cfg(unix)]
const PROVIDERS: &str = "env-provider";

#[cfg(unix)]
fn has_task_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(task_name)
}

/// Whether `name` is one AFT gives a task temp folder.
#[cfg(unix)]
pub fn task_name(name: &str) -> bool {
    name.len() == 12
        && name
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// This account's scratch parents in the computer's shared temp folder.
#[cfg(unix)]
pub fn scratch_parents() -> &'static ScratchParents {
    static PARENTS: std::sync::LazyLock<ScratchParents> =
        std::sync::LazyLock::new(|| ScratchParents::below(Path::new(SHARED_TEMP)));
    &PARENTS
}

/// The parent of every new task temp folder.
#[cfg(unix)]
pub fn managed_temp_root() -> &'static Path {
    static ROOT: std::sync::LazyLock<PathBuf> =
        std::sync::LazyLock::new(|| scratch_parents().current());
    &ROOT
}

/// Where the folders for environment provider checks live below the scratch
/// parent `root`.
#[cfg(unix)]
pub fn provider_root_in(root: &Path) -> PathBuf {
    root.join(PROVIDERS)
}

#[cfg(unix)]
pub fn provider_root() -> PathBuf {
    provider_root_in(managed_temp_root())
}

#[cfg(unix)]
pub fn is_managed(path: &Path) -> bool {
    scratch_parents().is_task_dir(path)
}

/// The scratch parents AFT recognizes directly below the temp folder `base`.
pub fn scratch_parents_below(base: &Path) -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        ScratchParents::below(base).all()
    }
    #[cfg(not(unix))]
    {
        vec![base.join(PARENT_NAME)]
    }
}

#[cfg(all(test, windows))]
#[test]
fn windows_keeps_the_plain_name_in_the_account_temp_folder() {
    let base = Path::new(r"C:\Users\me\AppData\Local\Temp");
    assert_eq!(scratch_parents_below(base), [base.join("aft-w")]);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    const TASK: &str = "012345abcdef";

    fn foreign(_: &Path, metadata: &std::fs::Metadata) -> u32 {
        metadata.uid().wrapping_add(1)
    }

    #[test]
    fn accounts_get_different_parents_in_the_shared_temp_folder() {
        let shared = Path::new(SHARED_TEMP);
        let first = ScratchParents::for_account(shared, 1000, foreign);
        let second = ScratchParents::for_account(shared, 1001, foreign);
        assert_eq!(first.current(), shared.join("aft-w-1000"));
        assert_eq!(second.current(), shared.join("aft-w-1001"));
        assert!(first.is_task_dir(&first.current().join(TASK)));
        assert!(!first.is_task_dir(&second.current().join(TASK)));
        // SAFETY: geteuid has no arguments and cannot fail.
        let own = format!("aft-w-{}", unsafe { libc::geteuid() });
        assert_eq!(managed_temp_root(), shared.join(own));
    }

    #[test]
    fn previous_parent_counts_only_while_this_account_owns_a_real_folder() {
        let shared = tempfile::tempdir().unwrap();
        let old = shared.path().join("aft-w");
        let task = old.join(TASK);
        let provider = provider_root_in(&old).join(TASK).join(TASK);
        let ours = ScratchParents::below(shared.path());
        let theirs = ScratchParents::for_account(shared.path(), ours.uid(), foreign);

        assert_eq!(ours.all(), [ours.current()], "the old folder is gone");
        assert!(!ours.is_task_dir(&task));

        std::fs::create_dir(&old).unwrap();
        assert_eq!(ours.all(), [ours.current(), old.clone()]);
        assert!(ours.is_task_dir(&task));
        assert!(ours.is_task_dir(&provider));
        assert_eq!(theirs.all(), [theirs.current()], "another account's");
        assert!(!theirs.is_task_dir(&task));
        assert!(!theirs.is_task_dir(&provider));
        assert!(theirs.is_task_dir(&theirs.current().join(TASK)));

        std::fs::remove_dir(&old).unwrap();
        std::os::unix::fs::symlink(shared.path(), &old).unwrap();
        assert_eq!(ours.all(), [ours.current()], "a link is not the folder");
        assert!(!ours.is_task_dir(&task));
    }

    /// macOS allows 104 bytes for a socket path, terminator included. The
    /// longest socket AFT makes beside a task folder must fit, and a command
    /// needs room for sockets of its own inside `TMPDIR`.
    #[test]
    fn socket_paths_fit_with_a_long_user_id() {
        const SOCKET_PATH_BYTES: usize = 104;
        let length = |uid| {
            let parents = ScratchParents::for_account(Path::new("/private/tmp"), uid, foreign);
            let task = parents.current().join(TASK);
            let broker = task.with_extension("gh-read.sock");
            (task.as_os_str().len(), broker.as_os_str().len())
        };
        let (task, broker) = length(999_999);
        assert_eq!((task, broker), (38, 51));
        assert!(SOCKET_PATH_BYTES - 1 - task >= 64, "room inside TMPDIR");
        let (task, broker) = length(u32::MAX);
        assert!(broker < SOCKET_PATH_BYTES);
        assert!(SOCKET_PATH_BYTES - 1 - task >= 60);
    }
}
