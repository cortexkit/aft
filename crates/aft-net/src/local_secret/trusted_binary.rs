//! File identities admitted for local-secret callers, not executable names.

use super::refusal::{Program, Refusal};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
mod macos_acl;

#[cfg(all(unix, any(test, feature = "test-support")))]
mod test_trust_anchor;
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use test_trust_anchor::{verify_path_with_test_trust_anchor, TestTrustAnchor};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileIdentity {
    pub device: u64,
    #[cfg(not(windows))]
    pub inode: u64,
    #[cfg(windows)]
    pub inode: u128,
}

#[derive(Clone, Debug)]
pub struct TrustedBinary {
    path: PathBuf,
    identity: FileIdentity,
    #[cfg(windows)]
    _protected: std::sync::Arc<Vec<std::fs::File>>,
}

impl PartialEq for TrustedBinary {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && self.identity == other.identity
    }
}
impl Eq for TrustedBinary {}

impl TrustedBinary {
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn test_fixture_image() -> Self {
        #[cfg(unix)]
        {
            static IMAGE: std::sync::OnceLock<(tempfile::TempDir, TrustedBinary)> =
                std::sync::OnceLock::new();
            IMAGE
                .get_or_init(|| {
                    let source = std::env::current_exe().unwrap();
                    let directory = tempfile::tempdir_in(source.parent().unwrap()).unwrap();
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(
                        directory.path(),
                        std::fs::Permissions::from_mode(0o700),
                    )
                    .unwrap();
                    let image = super::caller::copy_fixture_image(
                        &source,
                        &directory.path().join("trusted-image"),
                        directory.path(),
                    );
                    (directory, image)
                })
                .1
                .clone()
        }
        #[cfg(windows)]
        {
            let path = std::env::current_exe().unwrap().canonicalize().unwrap();
            let file = std::fs::File::open(&path).unwrap();
            Self {
                identity: windows_file_identity(&file).unwrap(),
                path,
                _protected: std::sync::Arc::new(vec![file]),
            }
        }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn identity(&self) -> FileIdentity {
        self.identity
    }
}

pub fn unverified(program: Program) -> Refusal<'static> {
    Refusal::SecretCallerUnverified { program }
}

/// Resolve the first executable on the call's PATH, including relative entries.
/// An untrusted first match is refused, never skipped in favour of a later one.
pub fn resolve(
    name: &OsStr,
    path: &OsStr,
    cwd: &Path,
    invoking_uid: u32,
    writable_roots: &[PathBuf],
    program: Program,
) -> Result<TrustedBinary, Refusal<'static>> {
    resolve_with(
        name,
        path,
        cwd,
        |candidate| verify_path(candidate, invoking_uid, writable_roots, program),
        program,
    )
}

pub fn resolve_with(
    name: &OsStr,
    path: &OsStr,
    cwd: &Path,
    verify: impl Fn(&Path) -> Result<TrustedBinary, Refusal<'static>>,
    program: Program,
) -> Result<TrustedBinary, Refusal<'static>> {
    resolve_with_candidate(name, path, cwd, verify, program).map_err(|(_, refusal)| refusal)
}

/// Return the rejected first candidate, when known, for a path-specific notice.
pub fn resolve_with_candidate(
    name: &OsStr,
    path: &OsStr,
    cwd: &Path,
    verify: impl Fn(&Path) -> Result<TrustedBinary, Refusal<'static>>,
    program: Program,
) -> Result<TrustedBinary, (Option<PathBuf>, Refusal<'static>)> {
    if !cwd.is_absolute()
        || name.is_empty()
        || Path::new(name).components().count() != 1
        || Path::new(name).file_name() != Some(name)
    {
        return Err((None, unverified(program)));
    }
    for entry in std::env::split_paths(path) {
        let candidate = cwd.join(entry).join(name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            match std::fs::metadata(&candidate) {
                Ok(metadata) if metadata.is_file() && metadata.mode() & 0o111 != 0 => {
                    return verify(&candidate).map_err(|error| (Some(candidate), error));
                }
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err((Some(candidate), unverified(program))),
            }
        }
        #[cfg(windows)]
        match std::fs::metadata(&candidate) {
            Ok(metadata) if metadata.is_file() => {
                return verify(&candidate).map_err(|error| (Some(candidate), error));
            }
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err((Some(candidate), unverified(program))),
        }
        #[cfg(not(any(unix, windows)))]
        let _ = candidate;
    }
    Err((None, unverified(program)))
}

/// Verify a protected installation without assuming a read-only sandbox.
/// User ownership is not proof of immutability. The plan-aware API uses the
/// Strict launcher's full write grants, or permits only the platform Homebrew
/// prefix under Unsandboxed, Host or Off plans.
pub fn verify_path(
    path: &Path,
    invoking_uid: u32,
    writable_roots: &[PathBuf],
    program: Program,
) -> Result<TrustedBinary, Refusal<'static>> {
    verify_path_with_policy(path, invoking_uid, writable_roots, program, false, None)
}

pub fn verify_path_with_policy(
    original: &Path,
    invoking_uid: u32,
    writable_roots: &[PathBuf],
    program: Program,
    allow_user_owned: bool,
    user_owned_prefix: Option<&Path>,
) -> Result<TrustedBinary, Refusal<'static>> {
    verify_path_impl(
        original,
        invoking_uid,
        writable_roots,
        program,
        allow_user_owned,
        user_owned_prefix,
        #[cfg(unix)]
        None,
        #[cfg(all(unix, any(test, feature = "test-support")))]
        None,
    )
}

/// The extra installation roots for macOS Git callers, not for Git that AFT runs itself.
#[cfg(unix)]
pub struct GitCallerInstallations<'a> {
    pub homebrew_cellars: &'a [&'a Path],
    pub applications: &'a Path,
}

#[cfg(unix)]
impl GitCallerInstallations<'_> {
    fn admits(&self, original: &Path, canonical: &Path) -> bool {
        if original
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return false;
        }
        for cellar in self.homebrew_cellars {
            if cellar
                .parent()
                .and_then(Path::parent)
                .is_some_and(|prefix| original.starts_with(prefix))
            {
                return canonical
                    .strip_prefix(cellar)
                    .is_ok_and(|rest| rest.components().count() > 0);
            }
        }
        if self.homebrew_cellars.iter().any(|cellar| {
            canonical
                .strip_prefix(cellar)
                .is_ok_and(|rest| rest.components().count() > 0)
        }) {
            return true;
        }
        let Ok(relative) = canonical.strip_prefix(self.applications) else {
            return false;
        };
        let mut components = relative.iter();
        components.next().is_some_and(|name| {
            let name = Path::new(name);
            name.extension() == Some(OsStr::new("app"))
                && name
                    .file_stem()
                    .is_some_and(|stem| stem.as_encoded_bytes().starts_with(b"Xcode"))
        }) && components.next() == Some(OsStr::new("Contents"))
            && components.next() == Some(OsStr::new("Developer"))
            && components.next().is_some()
    }
}

#[cfg(unix)]
pub fn verify_git_caller_installation(
    original: &Path,
    invoking_uid: u32,
    installations: &GitCallerInstallations<'_>,
) -> Result<TrustedBinary, Refusal<'static>> {
    verify_path_impl(
        original,
        invoking_uid,
        &[],
        Program::Git,
        true,
        None,
        Some(installations),
        #[cfg(any(test, feature = "test-support"))]
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn verify_path_impl(
    original: &Path,
    invoking_uid: u32,
    writable_roots: &[PathBuf],
    program: Program,
    allow_user_owned: bool,
    user_owned_prefix: Option<&Path>,
    #[cfg(unix)] git_installations: Option<&GitCallerInstallations<'_>>,
    #[cfg(all(unix, any(test, feature = "test-support")))] test_trust_anchor: Option<
        &TestTrustAnchor,
    >,
) -> Result<TrustedBinary, Refusal<'static>> {
    let path = original;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !path.is_absolute() {
            return Err(unverified(program));
        }
        let path = path.canonicalize().map_err(|_| unverified(program))?;
        if git_installations.is_some_and(|installations| !installations.admits(original, &path)) {
            return Err(unverified(program));
        }
        #[cfg(all(unix, any(test, feature = "test-support")))]
        if let Some(anchor) = test_trust_anchor {
            if !anchor.admits(original, &path, invoking_uid) {
                return Err(unverified(program));
            }
        }
        let mut roots = Vec::new();
        for root in writable_roots {
            if !root.is_absolute() {
                return Err(unverified(program));
            }
            let root = match root.canonicalize() {
                Ok(root) => root,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err(unverified(program)),
            };
            roots.push(root);
        }
        let metadata = std::fs::metadata(&path).map_err(|_| unverified(program))?;
        if !metadata.is_file() || metadata.mode() & 0o111 == 0 {
            return Err(unverified(program));
        }
        // The extra Git installations are caller-only: administrator-group
        // write access is normal there, but everyone-write access is not.
        let write_mask = if git_installations.is_some() {
            0o002
        } else {
            0o022
        };
        for ancestor in original.ancestors().chain(path.ancestors()) {
            #[cfg(all(unix, any(test, feature = "test-support")))]
            if test_trust_anchor.is_some_and(|anchor| anchor.is_above(ancestor)) {
                continue;
            }
            #[cfg(target_os = "macos")]
            if !macos_acl::is_safe(ancestor) {
                return Err(unverified(program));
            }
            let metadata = std::fs::symlink_metadata(ancestor).map_err(|_| unverified(program))?;
            let user_allowed = allow_user_owned
                && user_owned_prefix.is_none_or(|prefix| {
                    ancestor.starts_with(prefix) || prefix.starts_with(ancestor)
                })
                && !roots.iter().any(|root| ancestor.starts_with(root));
            if !(metadata.uid() == 0 || user_allowed && metadata.uid() == invoking_uid)
                || (!metadata.file_type().is_symlink() && metadata.mode() & write_mask != 0)
                || (!user_allowed && metadata.uid() == invoking_uid && metadata.mode() & 0o200 != 0)
                || (ancestor != path
                    && ancestor != original
                    && !metadata.is_dir()
                    && !metadata.file_type().is_symlink())
            {
                return Err(unverified(program));
            }
        }
        return Ok(TrustedBinary {
            path,
            identity: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        });
    }
    #[cfg(windows)]
    {
        let _ = (
            invoking_uid,
            writable_roots,
            allow_user_owned,
            user_owned_prefix,
        );
        windows_verify_path(path).map_err(|_| unverified(program))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, invoking_uid, writable_roots);
        Err(unverified(program))
    }
}

#[cfg(all(unix, any(test, feature = "test-support")))]
pub(super) fn verify_readonly_for_test(
    path: &Path,
    uid: u32,
    program: Program,
    anchor: Option<&TestTrustAnchor>,
) -> Result<TrustedBinary, Refusal<'static>> {
    verify_path_impl(path, uid, &[], program, true, None, None, anchor)
}

#[cfg(all(test, unix))]
fn secure_owner_and_mode(uid: u32, mode: u32, invoking_uid: u32) -> bool {
    (uid == 0 || uid == invoking_uid) && mode & 0o022 == 0
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn trusted_test_fixture_uses_a_private_non_group_writable_image() {
        use std::os::unix::fs::PermissionsExt;
        let image = super::TrustedBinary::test_fixture_image();
        assert_ne!(
            image.path(),
            std::env::current_exe().unwrap().canonicalize().unwrap()
        );
        assert_eq!(
            std::fs::metadata(image.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(image.path().parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    const PROGRAM: Program = Program::Ssh;

    fn fixture() -> tempfile::TempDir {
        let scratch = aft_base::test_support::manifest_dir().join("../../target/scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        tempfile::Builder::new()
            .prefix("trusted-binary-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(scratch)
            .unwrap()
    }

    fn binary(root: &Path) -> PathBuf {
        let bin = root.join("homebrew/bin");
        std::fs::create_dir_all(&bin).unwrap();
        for directory in [bin.parent().unwrap(), &bin] {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = bin.join("ssh");
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.canonicalize().unwrap()
    }

    fn uid() -> u32 {
        unsafe { libc::geteuid() }
    }

    #[test]
    fn trusted_binary_accepts_user_owned_homebrew_layout_and_records_identity() {
        let root = fixture();
        let path = binary(root.path());
        let anchor = TestTrustAnchor::new(root.path()).unwrap();
        let trusted = resolve_with(
            OsStr::new("ssh"),
            path.parent().unwrap().as_os_str(),
            &std::env::current_dir().unwrap(),
            |candidate| verify_readonly_for_test(candidate, uid(), PROGRAM, Some(&anchor)),
            PROGRAM,
        )
        .unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(metadata.uid(), uid());
        assert_eq!(trusted.path(), path);
        assert_eq!(trusted.identity().device, metadata.dev());
        assert_eq!(trusted.identity().inode, metadata.ino());
        // Also exercise the non-root owner branch on root-run build servers.
        assert!(secure_owner_and_mode(501, 0o755, 501));
        assert!(secure_owner_and_mode(0, 0o755, 501));
        assert!(!secure_owner_and_mode(502, 0o755, 501));
    }

    #[test]
    fn trusted_binary_test_anchor_ignores_only_ancestors_above_it() {
        let parent = tempfile::tempdir().unwrap();
        let private = parent.path().join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o770)).unwrap();
        let path = binary(&private);

        assert!(verify_path_with_policy(&path, uid(), &[], PROGRAM, true, None).is_err());
        let anchor = TestTrustAnchor::new(&private).unwrap();
        assert!(verify_readonly_for_test(&path, uid(), PROGRAM, Some(&anchor)).is_ok());

        let outside = binary(parent.path());
        let link = private.join("outside");
        symlink(outside, &link).unwrap();
        let link = private.canonicalize().unwrap().join("outside");
        assert!(verify_readonly_for_test(&link, uid(), PROGRAM, Some(&anchor)).is_err());
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(verify_readonly_for_test(&path, uid(), PROGRAM, Some(&anchor)).is_err());
    }

    #[test]
    fn trusted_binary_refuses_group_and_other_writable_files_and_ancestors() {
        let root = fixture();
        let path = binary(root.path());
        let anchor = TestTrustAnchor::new(root.path()).unwrap();
        assert!(verify_readonly_for_test(&path, uid(), PROGRAM, Some(&anchor)).is_ok());
        for component in [
            &path,
            path.parent().unwrap(),
            path.parent().unwrap().parent().unwrap(),
        ] {
            let original = std::fs::metadata(component).unwrap().permissions();
            for mode in [0o775, 0o757] {
                std::fs::set_permissions(component, std::fs::Permissions::from_mode(mode)).unwrap();
                assert_eq!(
                    verify_readonly_for_test(&path, uid(), PROGRAM, Some(&anchor)),
                    Err(unverified(PROGRAM)),
                    "writable component: {component:?} with mode {mode:o}"
                );
            }
            std::fs::set_permissions(component, original).unwrap();
        }
    }

    #[test]
    fn trusted_binary_refuses_foreign_owned_file_and_parent() {
        let root = fixture();
        let path = binary(root.path());
        for component in [&path, path.parent().unwrap()] {
            let invoking_uid = if uid() == 0 {
                std::os::unix::fs::chown(component, Some(1), None).unwrap();
                0
            } else {
                uid() + 1
            };
            assert_eq!(
                verify_path(&path, invoking_uid, &[], PROGRAM),
                Err(unverified(PROGRAM))
            );
            if uid() == 0 {
                std::os::unix::fs::chown(component, Some(0), None).unwrap();
            }
        }
    }

    #[test]
    fn trusted_binary_refuses_each_writable_root_and_relaxed_root() {
        let root = fixture();
        let path = binary(root.path());
        let anchor = TestTrustAnchor::new(root.path()).unwrap();
        let verify = |writable_roots: &[PathBuf]| {
            verify_path_with_test_trust_anchor(
                &path,
                uid(),
                writable_roots,
                PROGRAM,
                true,
                None,
                &anchor,
            )
        };
        for writable in [
            path.clone(),
            path.parent().unwrap().to_owned(),
            PathBuf::from("/"),
        ] {
            assert_eq!(verify(&[writable]), Err(unverified(PROGRAM)));
        }
        let alias = root.path().join("writable-alias");
        symlink(path.parent().unwrap(), &alias).unwrap();
        assert!(verify(&[std::env::current_dir().unwrap().join(alias)]).is_err());
        let admitted = verify(&[]).unwrap();
        assert_eq!(admitted.path(), path);
        assert_eq!(
            verify(&[
                path.with_file_name("missing"),
                path.parent().unwrap().to_owned()
            ]),
            Err(unverified(PROGRAM))
        );
    }

    #[test]
    fn trusted_binary_refuses_a_root_beneath_an_unreadable_parent() {
        // Root reads through mode-000 folders, so the permission error this
        // test needs never happens on root-run build servers.
        if uid() == 0 {
            return;
        }
        let root = fixture();
        let path = binary(root.path());
        let parent = root.path().join("unreadable");
        let writable = parent.join("writable");
        std::fs::create_dir_all(&writable).unwrap();
        let permissions = std::fs::metadata(&parent).unwrap().permissions();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        let resolution = writable.canonicalize();
        let result = verify_path(&path, uid(), &[writable], PROGRAM);
        std::fs::set_permissions(&parent, permissions).unwrap();
        assert_eq!(
            resolution.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(result, Err(unverified(PROGRAM)));
    }

    #[test]
    fn trusted_binary_does_not_skip_an_untrusted_path_match() {
        let root = fixture();
        let path = binary(root.path());
        let second = root.path().join("safe");
        std::fs::create_dir(&second).unwrap();
        std::fs::copy(&path, second.join("ssh")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777)).unwrap();
        let search =
            std::env::join_paths([path.parent().unwrap(), &second.canonicalize().unwrap()])
                .unwrap();
        assert_eq!(
            resolve(
                OsStr::new("ssh"),
                &search,
                &std::env::current_dir().unwrap(),
                uid(),
                &[],
                PROGRAM
            ),
            Err(unverified(PROGRAM))
        );
    }

    #[test]
    fn trusted_binary_resolves_relative_path_and_symlinks_but_not_nonexecutables() {
        let root = fixture();
        let path = binary(root.path());
        let anchor = TestTrustAnchor::new(root.path()).unwrap();
        let cwd = root.path().canonicalize().unwrap();
        let link = cwd.join("ssh-link");
        symlink(&path, &link).unwrap();
        let trusted = resolve_with(
            OsStr::new("ssh-link"),
            OsStr::new(""),
            &cwd,
            |path| verify_readonly_for_test(path, uid(), PROGRAM, Some(&anchor)),
            PROGRAM,
        )
        .unwrap();
        assert_eq!(trusted.path(), path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(resolve(
            OsStr::new("ssh-link"),
            OsStr::new(""),
            &cwd,
            uid(),
            &[],
            PROGRAM
        )
        .is_err());
        assert!(verify_path(&cwd, uid(), &[], PROGRAM).is_err());
        assert!(verify_path(&cwd.join("missing"), uid(), &[], PROGRAM).is_err());
    }
}

#[cfg(windows)]
fn windows_verify_path(path: &Path) -> std::io::Result<TrustedBinary> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
    };
    if !path.is_absolute() {
        return Err(std::io::Error::other("binary path is not absolute"));
    }
    let original = path;
    let path = path.canonicalize()?;
    let roots = ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)"];
    let under_system_root = roots
        .iter()
        .filter_map(std::env::var_os)
        .filter_map(|root| PathBuf::from(root).canonicalize().ok())
        .any(|root| {
            // Windows path comparison is case insensitive; canonical paths remove
            // reparse points and the component boundary excludes sibling prefixes.
            let path = path.to_string_lossy().to_lowercase();
            let root = root.to_string_lossy().to_lowercase();
            path.strip_prefix(&root)
                .is_some_and(|suffix| suffix.starts_with('\\'))
        });
    if !under_system_root || !path.is_file() {
        return Err(std::io::Error::other(
            "binary is outside a system installation root",
        ));
    }
    // Do not request write access. AccessCheck uses the invoking token against
    // the image's security descriptor, rather than trusting a readonly bit.
    let file = std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .open(&path)?;
    windows_refuse_writable(&file, false)?;
    let identity = windows_file_identity(&file)?;
    let mut protected = vec![file];
    let source = std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(original)?;
    windows_refuse_writable(&source, false)?;
    protected.push(source);
    for ancestor in path.ancestors().skip(1).chain(original.ancestors().skip(1)) {
        let directory = std::fs::OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(ancestor)?;
        windows_refuse_writable(&directory, true)?;
        protected.push(directory);
    }
    Ok(TrustedBinary {
        path,
        identity,
        _protected: std::sync::Arc::new(protected),
    })
}

#[cfg(windows)]
fn windows_refuse_writable(file: &std::fs::File, directory: bool) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            *,
        },
        Storage::FileSystem::{
            DELETE, FILE_ALL_ACCESS, FILE_APPEND_DATA, FILE_DELETE_CHILD, FILE_GENERIC_EXECUTE,
            FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
            FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
        },
    };
    let token = super::windows_job::user_token()?;
    let mut impersonation = std::ptr::null_mut();
    if unsafe {
        DuplicateToken(
            token.as_raw_handle(),
            SecurityImpersonation,
            &mut impersonation,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let impersonation = unsafe { OwnedHandle::from_raw_handle(impersonation) };
    let mut descriptor = std::ptr::null_mut();
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(std::io::Error::from_raw_os_error(status as i32));
    }
    let mut mapping = GENERIC_MAPPING {
        GenericRead: FILE_GENERIC_READ,
        GenericWrite: FILE_GENERIC_WRITE,
        GenericExecute: FILE_GENERIC_EXECUTE,
        GenericAll: FILE_ALL_ACCESS,
    };
    let mut privileges = vec![0u64; 128];
    let mut privileges_len = (privileges.len() * 8) as u32;
    let mut granted = 0;
    let mut allowed = 0;
    let result = unsafe {
        AccessCheck(
            descriptor,
            impersonation.as_raw_handle(),
            0x02000000, // MAXIMUM_ALLOWED: inspect every granted right, not an all-or-nothing mask.
            &mut mapping,
            privileges.as_mut_ptr().cast(),
            &mut privileges_len,
            &mut granted,
            &mut allowed,
        )
    };
    let error = std::io::Error::last_os_error();
    unsafe { LocalFree(descriptor) };
    if result == 0 {
        return Err(error);
    }
    let dangerous = DELETE
        | WRITE_DAC
        | WRITE_OWNER
        | if directory {
            FILE_DELETE_CHILD
        } else {
            FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_WRITE_ATTRIBUTES | FILE_WRITE_EA
        };
    if allowed != 0 && granted & dangerous != 0 {
        return Err(std::io::Error::other(
            "binary is writable by the invoking token",
        ));
    }
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn windows_confinement_trust_refuses_acl_control_and_ancestor_replacement_without_data_write() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, READ_CONTROL,
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("image.exe");
    std::fs::write(&path, "fixture").unwrap();
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::process::Command::new("icacls.exe")
                .arg(&self.0)
                .args(["/remove:d", "*S-1-1-0"])
                .output();
        }
    }
    for (path, is_directory) in [(path.as_path(), false), (directory.path(), true)] {
        let output = std::process::Command::new("icacls.exe")
            .arg(path)
            .args(["/deny", "*S-1-1-0:(WD,AD,WEA,WA)"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let _restore = Restore(path.to_owned());
        let file = std::fs::OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .custom_flags(if is_directory {
                FILE_FLAG_BACKUP_SEMANTICS
            } else {
                0
            })
            .open(path)
            .unwrap();
        if !is_directory {
            assert!(
                std::fs::OpenOptions::new().write(true).open(path).is_err(),
                "write-data denial was not enforced"
            );
        }
        assert!(
            windows_refuse_writable(&file, is_directory).is_err(),
            "ACL-control/replacement rights survived admission"
        );
    }
}

#[cfg(windows)]
pub fn windows_file_identity(
    file: &impl std::os::windows::io::AsRawHandle,
) -> std::io::Result<FileIdentity> {
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };
    let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(FileIdentity {
        device: info.VolumeSerialNumber,
        inode: u128::from_le_bytes(info.FileId.Identifier),
    })
}

#[cfg(windows)]
pub(crate) fn windows_process_image(
    process: &impl std::os::windows::io::AsRawHandle,
) -> std::io::Result<FileIdentity> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    if unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &mut len)
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let file = std::fs::File::open(PathBuf::from(std::ffi::OsString::from_wide(
        &path[..len as usize],
    )))?;
    windows_file_identity(&file)
}

#[cfg(all(test, windows))]
mod windows_confinement {
    use super::*;

    #[test]
    fn windows_confinement_trusted_image_uses_volume_and_full_file_id() {
        use std::os::windows::io::AsRawHandle;
        let process = super::super::windows_job::ProcessHandle::open(std::process::id()).unwrap();
        let expected = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(
            windows_process_image(&process.0).unwrap(),
            windows_file_identity(&expected).unwrap()
        );
        let other = std::fs::File::open(
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32\\cmd.exe"),
        )
        .unwrap();
        assert_ne!(
            windows_file_identity(&expected).unwrap(),
            windows_file_identity(&other).unwrap()
        );
        assert!(!process.0.as_raw_handle().is_null());
    }

    #[test]
    fn windows_confinement_trust_refuses_user_writable_and_outside_roots() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("ssh.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &file).unwrap();
        assert!(windows_verify_path(&file).is_err());
        // Check token writability independently of the installation-root rule,
        // so an early path rejection cannot hide a broken AccessCheck.
        assert!(windows_refuse_writable(&std::fs::File::open(&file).unwrap(), false).is_err());
        let cmd = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32\\cmd.exe");
        if token_is_elevated() {
            // An elevated administrator token (hosted CI runners) can replace
            // entries in the drive root, so every system binary is refused.
            // That is the intended fail-closed result for elevated callers.
            let refused = windows_verify_path(&cmd)
                .err()
                .expect("elevated token trusted cmd.exe");
            assert_eq!(
                refused.to_string(),
                "binary is writable by the invoking token"
            );
            return;
        }
        let trusted = windows_verify_path(&cmd).unwrap();
        assert_eq!(
            trusted.identity(),
            windows_file_identity(&std::fs::File::open(&cmd).unwrap()).unwrap()
        );
        assert!(resolve(
            OsStr::new("cmd.exe"),
            cmd.parent().unwrap().as_os_str(),
            temp.path(),
            0,
            &[],
            Program::Ssh
        )
        .is_ok());
    }

    fn token_is_elevated() -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION};
        let token = super::super::windows_job::user_token().unwrap();
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut written = 0u32;
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenElevation,
                (&mut elevation as *mut TOKEN_ELEVATION).cast(),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut written,
            )
        };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
        elevation.TokenIsElevated != 0
    }
}
