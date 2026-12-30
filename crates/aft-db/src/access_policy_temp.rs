use std::path::{Path, PathBuf};

#[cfg(unix)]
const SHARED_ROOTS: [&str; 4] = ["/tmp", "/var/tmp", "/private/tmp", "/private/var/tmp"];
#[cfg(not(unix))]
const SHARED_ROOTS: [&str; 0] = [];

/// Only these folders, not their parents or descendants, receive shared temp grants.
pub fn is_shared_root(path: &Path) -> bool {
    SHARED_ROOTS.iter().any(|root| path == Path::new(root))
}

pub fn is_shared_subtree(grant: &super::AccessGrant) -> bool {
    grant.kind == super::GrantKind::Subtree && is_shared_root(&grant.path)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static ROOTS_FOR_TEST: std::cell::RefCell<Option<Vec<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
thread_local! {
    static FOREIGN_ENTRY_FOR_TEST: std::cell::RefCell<Option<PathBuf>> =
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
    roots_for(own_root(), cfg!(target_os = "macos"))
}

pub(crate) fn head_roots(overridden: Option<&[PathBuf]>) -> Vec<PathBuf> {
    match overridden {
        Some(roots) => roots.iter().map(|root| super::policy_path(root)).collect(),
        None => head_roots_for(own_root(), cfg!(target_os = "macos")),
    }
}

fn own_root() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        std::env::var_os("TMPDIR").map(PathBuf::from)
    } else {
        Some(std::env::temp_dir())
    }
}

#[rustfmt::skip]
test_support_visibility! {
pub(crate) fn roots_for(own: Option<PathBuf>, macos: bool) -> Vec<PathBuf> {
    // Standalone plugin routes don't require the account to own the entry.
    roots_with(own, !macos)
}
}

fn head_roots_for(own: Option<PathBuf>, macos: bool) -> Vec<PathBuf> {
    let mut roots = roots_for(own, macos);
    if macos {
        roots.extend(SHARED_ROOTS.map(|path| super::policy_path(Path::new(path))));
    }
    roots
}

fn roots_with(own: Option<PathBuf>, shared: bool) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    roots.extend(own.filter(|root| !holds_home(&super::policy_path(root))));
    if shared {
        roots.extend(SHARED_ROOTS.map(PathBuf::from));
    }
    roots
        .into_iter()
        .filter(|root| root.is_absolute() && root.parent().is_some())
        .map(|root| super::policy_path(&root))
        .collect()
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
/// belongs to this account. On Unix all accounts can share `/tmp`, and a file of
/// another account there is not the agent's to use without a question. What
/// lies directly in a root and doesn't exist yet will be this account's.
pub(crate) fn entry_is_own(path: &Path, roots: &[PathBuf]) -> bool {
    #[cfg(all(test, unix))]
    if FOREIGN_ENTRY_FOR_TEST.with(|entry| entry.borrow().as_deref() == Some(path)) {
        return false;
    }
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
    managed_roots_below(bases.chain(SHARED_ROOTS.map(PathBuf::from)))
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
    OtherAccount,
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
            TempReason::OtherAccount => format!("temporary path '{folder}' belongs to another account; AFT changes only this account's entries under a shared temporary folder permission"),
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

    #[cfg(unix)]
    #[test]
    fn shared_temp_roots_are_available_to_heads_on_linux_and_macos() {
        let own = PathBuf::from("/aft-test-own-temp");
        let mut expected = vec![super::super::policy_path(&own)];
        expected.extend(
            ["/tmp", "/var/tmp", "/private/tmp", "/private/var/tmp"]
                .map(|path| super::super::policy_path(Path::new(path))),
        );
        for macos in [false, true] {
            assert_eq!(head_roots_for(Some(own.clone()), macos), expected);
            assert_eq!(head_roots_for(None, macos), expected[1..]);
        }
        assert_eq!(roots_for(Some(own), true), expected[..1]);
    }

    #[cfg(unix)]
    fn policy_in_shared_temp() -> (tempfile::TempDir, super::super::AccessPolicy, PathBuf) {
        use super::super::AccessPolicy;
        let shared = if cfg!(target_os = "macos") {
            "/private/tmp"
        } else {
            "/tmp"
        };
        let root = super::super::policy_path(Path::new(shared));
        let fixture = tempfile::tempdir_in(&root).unwrap();
        let mut policy = AccessPolicy::from_config(
            &crate::config::Config::default(),
            &fixture.path().join("unused-storage"),
            vec![fixture.path().join("project")],
            &fixture.path().join("home"),
        );
        policy.allow_head_temp(None);
        (fixture, policy, root)
    }

    #[cfg(unix)]
    #[test]
    fn shared_temp_reads_judge_where_a_link_leads() {
        use super::super::{policy_path, AccessDecision, AccessOperation};
        let (fixture, policy, _) = policy_in_shared_temp();
        let regular = fixture.path().join("regular.txt");
        std::fs::write(&regular, "account-owned file").unwrap();
        let inside = fixture.path().join("inside.txt");
        let outside = fixture.path().join("outside.txt");
        std::os::unix::fs::symlink(&regular, &inside).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", &outside).unwrap();
        for (path, expected) in [
            (inside, AccessDecision::Allow),
            (outside, AccessDecision::Ask),
        ] {
            assert_eq!(
                policy.decide_resolved(AccessOperation::Read, &policy_path(&path), false),
                expected
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn shared_temp_saved_root_keeps_file_and_tree_guards() {
        use super::super::{AccessDecision, AccessDenial, AccessGrant, AccessOperation, GrantKind};
        let (fixture, mut policy, root) = policy_in_shared_temp();
        let child = fixture.path().join("ordinary.txt");
        let tree = fixture.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(&child, "scratch").unwrap();
        let database = tree.join("fixture.sqlite");
        std::fs::write(&database, "database").unwrap();
        let linked = fixture.path().join("linked.txt");
        std::fs::write(&linked, "more than one name").unwrap();
        std::fs::hard_link(&linked, fixture.path().join("alias.txt")).unwrap();
        let socket = fixture.path().join("special");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let scratch = fixture.path().join("other-session-shared-temp-test");
        policy.standalone_managed_temp_roots.push(scratch.clone());
        policy.grants.push(AccessGrant {
            path: root.clone(),
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        });
        assert!(policy.reads_through_head_temp(&child));
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            assert!(policy.shell_grants(operation).is_empty());
            assert_eq!(
                policy.decide_resolved(operation, &child, false),
                AccessDecision::Allow
            );
            for (path, reason) in [
                (&database, TempReason::SqliteFile),
                (&linked, TempReason::HardLink),
                (&socket, TempReason::SpecialFile),
                (&scratch, TempReason::OtherSessionScratch),
            ] {
                assert_eq!(
                    policy.decide_resolved(operation, path, false),
                    AccessDecision::Deny(AccessDenial::UnsafeTemp(TempDenial::new(path, reason)))
                );
            }
        }
        for operation in [AccessOperation::Read, AccessOperation::Write] {
            assert_eq!(
                policy.decide_resolved(operation, &root, false),
                AccessDecision::Allow,
                "{operation:?}"
            );
        }
        assert_eq!(
            policy.decide_tree_write(&root),
            AccessDecision::Deny(AccessDenial::UnsafeTemp(TempDenial::new(
                &root,
                TempReason::ProtectedRoot,
            )))
        );
        assert_eq!(
            policy.decide_tree_write(&tree),
            AccessDecision::Deny(AccessDenial::UnsafeTemp(TempDenial::new(
                &database,
                TempReason::SqliteFile,
            )))
        );
        for (path, kind) in [
            (fixture.path(), GrantKind::Subtree),
            (linked.as_path(), GrantKind::File),
        ] {
            policy.grants.push(AccessGrant {
                path: path.to_path_buf(),
                kind,
                operation: AccessOperation::Read,
            });
            assert_eq!(
                policy.decide_resolved(AccessOperation::Read, &linked, false),
                AccessDecision::Allow
            );
            assert!(!policy.reads_through_head_temp(&linked));
            policy.grants.pop();
        }
    }

    #[cfg(unix)]
    #[test]
    fn shared_temp_saved_root_replaces_only_the_read_ownership_question() {
        use super::super::{AccessDecision, AccessDenial, AccessGrant, AccessOperation, GrantKind};
        let (fixture, mut policy, root) = policy_in_shared_temp();
        let file = fixture.path().join("another-account.txt");
        std::fs::write(&file, "fixture").unwrap();
        // Simulate another owner; unprivileged test runners can't change ownership.
        FOREIGN_ENTRY_FOR_TEST.with(|entry| entry.replace(Some(file.clone())));
        assert_eq!(
            policy.decide_resolved(AccessOperation::Read, &file, false),
            AccessDecision::Ask
        );
        policy.grants.push(AccessGrant {
            path: root,
            kind: GrantKind::Subtree,
            operation: AccessOperation::Write,
        });
        assert_eq!(
            policy.decide_resolved(AccessOperation::Read, &file, false),
            AccessDecision::Allow
        );
        assert_eq!(
            policy.decide_resolved(AccessOperation::Write, &file, false),
            AccessDecision::Deny(AccessDenial::UnsafeTemp(TempDenial::new(
                &file,
                TempReason::OtherAccount
            )))
        );
        assert_eq!(
            policy.decide_command_target(AccessOperation::Read, &file),
            AccessDecision::Ask
        );
        FOREIGN_ENTRY_FOR_TEST.with(|entry| entry.replace(None));
    }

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
