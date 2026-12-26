use std::path::{Path, PathBuf};

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static ROOTS_FOR_TEST: std::cell::RefCell<Option<Vec<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

/// Restores the previous temp-root override when dropped.
#[cfg(any(test, feature = "test-support"))]
pub struct RootsOverride(Option<Vec<PathBuf>>);

#[cfg(any(test, feature = "test-support"))]
impl Drop for RootsOverride {
    fn drop(&mut self) {
        let previous = self.0.take();
        ROOTS_FOR_TEST.with(|roots| *roots.borrow_mut() = previous);
    }
}

/// Make this thread's access policies treat `roots` as the only system temp
/// directories, so a test can exercise the temp guards on a directory it owns
/// instead of the host's real `/tmp`.
#[cfg(any(test, feature = "test-support"))]
pub fn override_roots_for_test(roots: Vec<PathBuf>) -> RootsOverride {
    RootsOverride(ROOTS_FOR_TEST.with(|current| current.borrow_mut().replace(roots)))
}

/// The temp-root override installed on the calling thread, if any. Read it on
/// the request thread: policy construction may run on the bounded IO helper.
pub fn roots_override() -> Option<Vec<PathBuf>> {
    #[cfg(any(test, feature = "test-support"))]
    {
        ROOTS_FOR_TEST.with(|roots| roots.borrow().clone())
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        None
    }
}

/// Every system temp directory the standalone temp guards cover.
pub fn guard_roots(overridden: Option<&[PathBuf]>) -> Vec<PathBuf> {
    match overridden {
        Some(roots) => roots.iter().map(|root| super::policy_path(root)).collect(),
        None => crate::system_temp::system_temp_roots()
            .iter()
            .map(|path| super::policy_path(path))
            .collect(),
    }
}

/// The temp directories a standalone call may use without an outside ask.
pub fn allowed_roots(overridden: Option<&[PathBuf]>) -> Vec<PathBuf> {
    match overridden {
        Some(roots) => roots.iter().map(|root| super::policy_path(root)).collect(),
        None => roots(),
    }
}

pub(crate) fn roots() -> Vec<PathBuf> {
    let own = if cfg!(target_os = "macos") {
        std::env::var_os("TMPDIR").map(PathBuf::from)
    } else {
        Some(std::env::temp_dir())
    };
    roots_for(own, cfg!(target_os = "macos"))
}

#[rustfmt::skip]
test_support_visibility! {
pub(crate) fn roots_for(own: Option<PathBuf>, macos: bool) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    roots.extend(own.filter(|root| !holds_home(&super::policy_path(root))));
    #[cfg(unix)]
    if !macos {
        roots.extend(["/tmp", "/var/tmp", "/private/tmp", "/private/var/tmp"].map(PathBuf::from));
    }
    #[cfg(not(unix))]
    let _ = macos;
    roots
        .into_iter()
        .filter(|root| root.is_absolute() && root.parent().is_some())
        .map(|root| super::policy_path(&root))
        .collect()
}
}

/// Whether `root` is this account's home folder or a folder above it. A
/// `TMPDIR` that points there would open every file of the person as
/// temporary. `HOME` can name another folder than the account's own home; it
/// counts only if it is `root` itself, because isolated runs often keep a home
/// of their own in the real temporary folder.
fn holds_home(root: &Path) -> bool {
    use crate::policy_path::{permission_reaches, same_permission_path};
    static ACCOUNT_HOME: std::sync::LazyLock<Option<PathBuf>> = std::sync::LazyLock::new(|| {
        aft_base::production_storage::resolve_account_home_dir()
            .map(|home| super::policy_path(&home))
    });
    ACCOUNT_HOME
        .as_deref()
        .is_some_and(|home| permission_reaches(home, root))
        || ["HOME", "USERPROFILE"]
            .into_iter()
            .find_map(aft_base::environment::non_empty_os_var)
            .is_some_and(|home| same_permission_path(&super::policy_path(Path::new(&home)), root))
}

/// Whether `path`, or its nearest existing folder below one of `roots`,
/// belongs to this account. On Linux all accounts share `/tmp`, and a file of
/// another account there is not the agent's to use without a question. What
/// lies directly in a root and doesn't exist yet will be this account's.
pub(crate) fn entry_is_own(path: &Path, roots: &[PathBuf]) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments and cannot fail.
        let account = unsafe { libc::geteuid() };
        let below_root = path
            .ancestors()
            .take_while(|entry| !roots.iter().any(|root| root.as_path() == *entry))
            .map(Path::to_path_buf)
            .collect::<Vec<_>>();
        crate::bounded_io::run(path, None, move |_| {
            for entry in below_root {
                match std::fs::symlink_metadata(&entry) {
                    Ok(metadata) => return Ok(metadata.uid() == account),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Ok(false),
                }
            }
            Ok(true)
        })
        .unwrap_or(false)
    }
    // Windows gives each account its own temporary folder.
    #[cfg(not(unix))]
    {
        let _ = (path, roots);
        true
    }
}

/// Folders whose contents are task scratch, wherever a temp folder may be.
/// Another account's scratch is not listed: its own permissions protect it.
pub fn managed_roots() -> Vec<PathBuf> {
    let bases = std::iter::once(std::env::temp_dir());
    #[cfg(unix)]
    let bases =
        bases.chain(["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"].map(PathBuf::from));
    managed_roots_below(bases)
}

fn managed_roots_below(bases: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    bases
        .into_iter()
        .flat_map(|base| crate::task_temp_reads::scratch_parents_below(&base))
        .map(|root| super::policy_path(&root))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TempReason {
    SqliteFile,
    HardLink,
    OtherSessionScratch,
    Unreadable,
    SpecialFile,
    ProtectedRoot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempDenial {
    pub entry: PathBuf,
    pub reason: TempReason,
}

const SPECIAL_FILE_MESSAGE: &str =
    "AFT changes only regular files, folders and symbolic links under the temporary directory";
const PROTECTED_ROOT_MESSAGE: &str = "AFT does not replace or remove temporary directory roots";

impl TempDenial {
    #[rustfmt::skip]
    test_support_visibility! {
pub(crate) fn new(entry: &Path, reason: TempReason) -> Self {
        Self {
            entry: entry.to_path_buf(),
            reason,
        }
    }
}

    /// The refusal of a read says how to go on, and it does not speak of a
    /// change.
    pub fn message(
        &self,
        requested: &Path,
        canonical_requested: &Path,
        operation: super::AccessOperation,
    ) -> String {
        let read = operation == super::AccessOperation::Read;
        let folder = requested.display();
        // Checks use canonical paths; render descendants under the caller's spelling.
        let rendered_entry = match self.entry.strip_prefix(canonical_requested) {
            Ok(relative) if relative.as_os_str().is_empty() => requested.to_path_buf(),
            Ok(relative) => requested.join(relative),
            // An entry outside the checked request cannot be rebased; keep its checked spelling.
            Err(_) => self.entry.clone(),
        };
        let entry = rendered_entry.display();
        match self.reason {
            TempReason::SqliteFile if read => format!("temporary path '{folder}' contains a SQLite file ('{entry}'); AFT does not open SQLite files under the temporary directory, because they can be another program's live database"),
            TempReason::HardLink if read => format!("temporary path '{folder}' contains a file with more than one hard link ('{entry}'); AFT does not open a file with more than one hard link under the temporary directory, because another link can be outside it. Make a copy in your scratch folder with cp, and read the copy."),
            TempReason::SqliteFile => format!("temporary path '{folder}' contains a SQLite file ('{entry}'); AFT does not change SQLite files under the temporary directory, because they can be another program's live database"),
            TempReason::HardLink => format!("temporary path '{folder}' contains a file with more than one hard link ('{entry}'); AFT does not change hard-linked files under the temporary directory, because another link can be outside it"),
            TempReason::OtherSessionScratch => format!("temporary path '{folder}' is another session's scratch folder; AFT changes only this session's scratch folders"),
            TempReason::Unreadable => format!("temporary path '{folder}' could not be fully checked ('{entry}' could not be read)"),
            TempReason::SpecialFile => format!("temporary path '{folder}' contains a special file ('{entry}'); {SPECIAL_FILE_MESSAGE}"),
            TempReason::ProtectedRoot => format!("temporary path '{folder}' is a temporary directory root; {PROTECTED_ROOT_MESSAGE}"),
        }
    }
}

/// Whether the temp guards handle `path` as a file of a SQLite database.
pub fn is_sqlite_file(path: &Path) -> bool {
    has_sqlite_name(path) || crate::project_content::is_sqlite_or_metadata(path)
}

/// Prefilter a recorded name without checking the current filesystem.
#[cfg(target_os = "linux")]
pub fn has_sqlite_file_name(path: &Path, is_dir: bool) -> bool {
    has_sqlite_name(path) || aft_base::project_content::has_sqlite_or_metadata_name(path, is_dir)
}

fn has_sqlite_name(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        name.to_string_lossy()
            .to_ascii_lowercase()
            .contains(".sqlite")
    })
}

/// Checks run before a temp allowance, never after opening data for modification.
/// `admit_sqlite` is [`super::AccessPolicy::delete_checks_open_files`].
pub(crate) fn safe_file(path: &Path, admit_sqlite: bool) -> Result<(), TempDenial> {
    let admitted = admit_sqlite && !aft_base::os_metadata::is_os_metadata_path(path);
    if !admitted && is_sqlite_file(path) {
        return Err(TempDenial::new(path, TempReason::SqliteFile));
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return if error.kind() == std::io::ErrorKind::NotFound
                || names_nothing(&error, cfg!(windows))
            {
                Ok(())
            } else {
                Err(TempDenial::new(path, TempReason::Unreadable))
            }
        }
    };
    if metadata.is_dir() || metadata.file_type().is_symlink() {
        return Ok(());
    }
    if !metadata.is_file() {
        return Err(TempDenial::new(path, TempReason::SpecialFile));
    }
    single_link(path, &metadata)
}

/// Whether `error` says the spelling cannot name any file at all. Win32 rejects
/// a literal glob (`src\*.ts`) or two paths joined by a space with
/// ERROR_INVALID_NAME (123) instead of "not found". Nothing exists at such a
/// spelling, so there is no hard link or database to refuse; the access probe
/// that follows still decides whether the spelling is usable, and a glob's
/// concrete matches are each validated on their own.
fn names_nothing(error: &std::io::Error, windows: bool) -> bool {
    windows && error.raw_os_error() == Some(123)
}

#[cfg(unix)]
fn single_link(path: &Path, metadata: &std::fs::Metadata) -> Result<(), TempDenial> {
    use std::os::unix::fs::MetadataExt;
    if metadata.nlink() == 1 {
        Ok(())
    } else {
        Err(TempDenial::new(path, TempReason::HardLink))
    }
}

#[cfg(windows)]
fn single_link(path: &Path, _metadata: &std::fs::Metadata) -> Result<(), TempDenial> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let Ok(file) = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
    else {
        return Err(TempDenial::new(path, TempReason::Unreadable));
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
        Err(TempDenial::new(path, TempReason::Unreadable))
    } else if info.nNumberOfLinks == 1 {
        Ok(())
    } else {
        Err(TempDenial::new(path, TempReason::HardLink))
    }
}

#[cfg(not(any(unix, windows)))]
fn single_link(path: &Path, _metadata: &std::fs::Metadata) -> Result<(), TempDenial> {
    Err(TempDenial::new(path, TempReason::Unreadable))
}

pub(crate) fn safe_tree(
    path: &Path,
    managed_roots: &[PathBuf],
    owned: bool,
    admit_sqlite: bool,
) -> Result<(), TempDenial> {
    if std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return safe_file(path, admit_sqlite);
    }
    let mut pending = vec![path.to_path_buf()];
    while let Some(path) = pending.pop() {
        if !owned
            && (managed_roots.iter().any(|root| path.starts_with(root))
                || crate::task_temp_reads::is_scratch(&path))
        {
            return Err(TempDenial::new(&path, TempReason::OtherSessionScratch));
        }
        safe_file(&path, admit_sqlite)?;
        if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
            let Ok(entries) = std::fs::read_dir(&path) else {
                return Err(TempDenial::new(&path, TempReason::Unreadable));
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    return Err(TempDenial::new(&path, TempReason::Unreadable));
                };
                pending.push(entry.path());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both this account's scratch folder and the one earlier versions shared
    /// are off limits to other sessions; the shared one only while it is a
    /// real folder this account owns.
    #[cfg(unix)]
    #[test]
    fn managed_roots_cover_the_previous_folder_only_while_it_is_ours() {
        let temp = tempfile::tempdir().unwrap();
        let base = crate::access_policy::policy_path(temp.path());
        // SAFETY: geteuid has no arguments and cannot fail.
        let own = base.join(format!("aft-w-{}", unsafe { libc::geteuid() }));
        let old = base.join("aft-w");
        let roots = || managed_roots_below([base.clone()]);
        assert_eq!(roots(), [own.clone()]);
        std::fs::create_dir(&old).unwrap();
        assert_eq!(roots(), [own.clone(), old.clone()]);
        let scratch = old.join("012345abcdef");
        std::fs::create_dir(&scratch).unwrap();
        assert_eq!(
            safe_tree(&scratch, &roots(), false, false),
            Err(TempDenial::new(&scratch, TempReason::OtherSessionScratch))
        );
        std::fs::remove_dir_all(&old).unwrap();
        std::os::unix::fs::symlink(&base, &old).unwrap();
        assert_eq!(roots(), [own]);
    }

    /// `/etc` stands for the shared `/tmp`: both belong to root.
    #[cfg(unix)]
    #[test]
    fn entries_of_another_account_are_not_own() {
        // SAFETY: geteuid has no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: every file here belongs to this account");
            return;
        }
        let root = std::fs::canonicalize("/etc").unwrap();
        let roots = [root.clone()];
        assert!(!entry_is_own(&root.join("hosts"), &roots));
        // A new file in a folder of another account.
        assert!(!entry_is_own(&root.join("ssl/no-such-file"), &roots));
        assert!(entry_is_own(&root.join("no-such-file"), &roots));
        let temp = tempfile::tempdir().unwrap();
        let own = temp.path().join("own.txt");
        std::fs::write(&own, "own").unwrap();
        assert!(entry_is_own(&own, &[temp.path().to_path_buf()]));
    }

    #[test]
    fn the_home_folder_is_no_temporary_folder() {
        let policy_path = crate::access_policy::policy_path;
        let mut homes: Vec<_> = aft_base::production_storage::resolve_account_home_dir()
            .into_iter()
            .collect();
        for home in homes.clone() {
            homes.extend(home.parent().map(Path::to_path_buf));
        }
        homes.extend(aft_base::environment::non_empty_os_var("HOME").map(PathBuf::from));
        assert!(!homes.is_empty());
        for home in homes {
            assert!(roots_for(Some(home.clone()), true).is_empty(), "{home:?}");
            let below = home.join("no-such-folder/tmp");
            assert_eq!(roots_for(Some(below.clone()), true), [policy_path(&below)]);
        }
        // Without a usable `TMPDIR`, the shared folders stay.
        #[cfg(unix)]
        assert!(!roots_for(Some(PathBuf::from("/")), false).is_empty());
    }

    #[test]
    fn temp_denial_message_keeps_entry_outside_canonical_request() {
        let denial = TempDenial::new(Path::new("outside/file.sqlite"), TempReason::SqliteFile);
        assert_eq!(
            denial.message(
                Path::new("caller/folder"),
                Path::new("canonical/folder"),
                super::super::AccessOperation::Write,
            ),
            "temporary path 'caller/folder' contains a SQLite file ('outside/file.sqlite'); AFT does not change SQLite files under the temporary directory, because they can be another program's live database"
        );
    }

    /// Only Windows's "this cannot be a name" error (123) names nothing; the
    /// same number elsewhere and other errors still fail closed.
    #[test]
    fn temp_guard_invalid_name_error_names_nothing_only_on_windows() {
        let invalid = std::io::Error::from_raw_os_error(123);
        assert!(names_nothing(&invalid, true));
        assert!(!names_nothing(&invalid, false));
        assert!(!names_nothing(&std::io::Error::from_raw_os_error(5), true));
    }

    /// An unmatched glob or two paths joined by a space under a temp directory
    /// resolves to no file, so the temp guard has no metadata to refuse. A
    /// hard-linked file in the same directory is still refused.
    #[test]
    fn temp_guard_accepts_unstattable_spellings_but_not_hard_links() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        assert!(safe_file(&src.join("*.ts"), false).is_ok());
        let compound = PathBuf::from(format!("{} {}", src.display(), temp.path().display()));
        assert!(safe_file(&compound, false).is_ok());
        let file = src.join("a.ts");
        std::fs::write(&file, "export {};\n").unwrap();
        std::fs::hard_link(&file, src.join("b.ts")).unwrap();
        assert_eq!(
            safe_file(&file, false),
            Err(TempDenial::new(&file, TempReason::HardLink))
        );
    }
}
