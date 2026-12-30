//! Filesystem identity used only for policy comparisons.

use std::io;
use std::path::{Component, Path, PathBuf};

use crate::path_aliases::fold;
use crate::path_identity::normalize_path;

/// Canonicalize a path that may no longer exist (pending callgraph paths
/// legitimately include deleted files): canonicalize the nearest existing
/// ancestor of the ORIGINAL spelling and re-append the missing tail, so alias
/// spellings (macOS /var vs /private/var) normalize even for dead paths.
///
/// Symlink semantics match the callgraph store's `normalize_file_path`
/// (filesystem-first): `root/link/../x` where `link` targets a foreign
/// directory canonicalizes to the FOREIGN parent, not a lexical `root/x`.
/// Lexical `.`/`..` resolution applies only past the deepest existing
/// component (a nonexistent component cannot be a symlink) and to the tail
/// appended onto an already-canonical, symlink-free base.
/// Component-wise lenient canonicalization with filesystem-first semantics
/// (matching the callgraph store's `normalize_file_path`): each existing
/// component — including symlinks — resolves through the filesystem; genuinely
/// absent components accumulate on a missing stack and resolve lexically. `..`
/// pops the missing stack first, and only when the stack is empty does it take
/// the parent of the canonical base (symlink-free, so a lexical parent is
/// sound there). Handles re-entry: in `dead/../link/../x`, `dead/..` drains
/// back to the existing base and `link` (a symlink) resolves through the
/// filesystem instead of being erased lexically.
///
/// Returns `None` — and containment fails closed — where realpath would not
/// resolve either: a dangling symlink or other filesystem error on an existing
/// component (the store falls back to the raw spelling for those, which
/// `relative_path` keeps as an absolute out-of-root key), and `..` traversal
/// through a non-directory (realpath ENOTDIR).
#[doc(hidden)]
pub fn canonicalize_lenient(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    if crate::network_share::withheld(path) {
        return None;
    }
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(canonical);
    }
    let mut resolved = PathBuf::new();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                resolved.push(component.as_os_str());
                // Canonicalize the anchor so a missing child directly under a
                // drive/UNC root compares in the same (verbatim) spelling as a
                // canonicalized root on Windows; "/" is a no-op on Unix.
                if let Ok(canonical_anchor) = std::fs::canonicalize(&resolved) {
                    resolved = canonical_anchor;
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if missing.pop().is_none() {
                    if !resolved.as_os_str().is_empty() && !resolved.is_dir() {
                        // `file/..` — realpath rejects with ENOTDIR.
                        return None;
                    }
                    resolved.pop();
                }
            }
            Component::Normal(name) => {
                if missing.is_empty() {
                    let candidate = resolved.join(name);
                    match std::fs::canonicalize(&candidate) {
                        Ok(canonical) => resolved = canonical,
                        Err(_) => match std::fs::symlink_metadata(&candidate) {
                            // Genuinely absent: lexical from here until `..`
                            // drains back.
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                missing.push(name.to_owned())
                            }
                            // Exists but does not canonicalize (dangling
                            // symlink) or the probe itself failed: fail closed.
                            _ => return None,
                        },
                    }
                } else {
                    missing.push(name.to_owned());
                }
            }
        }
    }
    for name in missing {
        resolved.push(name);
    }
    Some(resolved)
}

/// Identity for policy comparisons only. Tool return paths retain their existing
/// resolution contract, including the unchanged spelling when unrestricted.
pub fn policy_path(path: &Path) -> PathBuf {
    let bounded = BOUNDED_POLICY_PATHS.with(|slot| slot.borrow().clone());
    if let Some(state) = bounded {
        if state.error.borrow().is_none() {
            *state.progress.lock().unwrap_or_else(|e| e.into_inner()) = path.to_path_buf();
            match crate::bounded_io::run(path, None, |path| try_policy_path(&path)) {
                Ok(path) => return path,
                Err(error) => *state.error.borrow_mut() = Some(error),
            }
        }
        // The enclosing resolution must reject this entire policy. Do not run
        // more filesystem work after its first failure.
        return crate::path_identity::normalize_path(path);
    }
    if crate::network_share::withheld(path) {
        return crate::network_share::as_written(path);
    }
    try_policy_path(path).unwrap_or_else(|_| normalize_path(&absolute_policy_path(path)))
}

/// [`policy_path`] for many paths of one policy. It looks at each folder once,
/// and once at an entry that doesn't exist: most places that a policy names
/// don't, and resolving each from the root again takes most of its time.
#[derive(Default)]
pub struct PolicyPaths {
    seen: std::collections::HashMap<PathBuf, PathBuf>,
    /// Resolved folders that don't exist, so nothing in them does either.
    absent: std::collections::HashSet<PathBuf>,
}

impl PolicyPaths {
    /// The same as `policy_path(path)`.
    pub fn resolve(&mut self, path: &Path) -> PathBuf {
        if let Some(resolved) = self.seen.get(path) {
            return resolved.clone();
        }
        let resolved = match (path.parent(), path.file_name()) {
            (Some(folder), Some(name)) if path.is_absolute() => {
                let folder = self.folder(folder);
                let entry = folder.join(name);
                if self.absent.contains(&folder) || missing(&entry) {
                    entry
                } else {
                    policy_path(path)
                }
            }
            _ => policy_path(path),
        };
        self.seen.insert(path.to_path_buf(), resolved.clone());
        resolved
    }

    /// The folder of `path`, resolved, with the entry's own name in it. For an
    /// entry that is a link, this is the link and not where it leads.
    pub fn entry(&mut self, path: &Path) -> Option<PathBuf> {
        Some(self.folder(path.parent()?).join(path.file_name()?))
    }

    fn folder(&mut self, folder: &Path) -> PathBuf {
        if let Some(resolved) = self.seen.get(folder) {
            return resolved.clone();
        }
        // A policy names many folders of programs that aren't installed. Below a
        // resolved folder, one look tells that such a folder doesn't exist.
        let below = match (folder.parent(), folder.file_name()) {
            (Some(parent), Some(name)) if folder.is_absolute() => {
                let parent = self.folder(parent);
                let entry = parent.join(name);
                (self.absent.contains(&parent) || missing(&entry)).then_some(entry)
            }
            _ => None,
        };
        let (resolved, absent) = match below {
            Some(entry) => (entry, true),
            None => {
                let resolved = policy_path(folder);
                let absent = missing(&resolved);
                (resolved, absent)
            }
        };
        if absent {
            self.absent.insert(resolved.clone());
        }
        self.seen.insert(folder.to_path_buf(), resolved.clone());
        resolved
    }
}

/// Whether nothing has this name. `false` when that can't be told.
fn missing(path: &Path) -> bool {
    let look = |path: &Path| matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound);
    if BOUNDED_POLICY_PATHS.with(|slot| slot.borrow().is_some()) {
        return crate::bounded_io::run(path, None, move |path| Ok(look(&path))).unwrap_or(false);
    }
    !crate::network_share::withheld(path) && look(path)
}

struct BoundedPolicyPaths {
    progress: std::sync::Arc<std::sync::Mutex<PathBuf>>,
    error: std::cell::RefCell<Option<std::io::Error>>,
}

thread_local! {
    static BOUNDED_POLICY_PATHS: std::cell::RefCell<Option<std::rc::Rc<BoundedPolicyPaths>>> = const { std::cell::RefCell::new(None) };
}

/// Resolve a complete policy with isolated filesystem probes, rejecting all of
/// its derived authority if any probe fails. The caller supplies the I/O budget.
pub fn with_bounded_policy_paths<T>(
    progress: std::sync::Arc<std::sync::Mutex<PathBuf>>,
    work: impl FnOnce() -> T,
) -> std::io::Result<T> {
    struct Restore(Option<std::rc::Rc<BoundedPolicyPaths>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BOUNDED_POLICY_PATHS.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let state = std::rc::Rc::new(BoundedPolicyPaths {
        progress,
        error: Default::default(),
    });
    let _restore = Restore(BOUNDED_POLICY_PATHS.with(|slot| slot.replace(Some(state.clone()))));
    let value = work();
    let error = state.error.borrow_mut().take();
    match error {
        Some(error) => Err(error),
        None => Ok(value),
    }
}

const MAX_LINK_HOPS: usize = 40;

#[cfg(unix)]
const LINK_LOOP_ERROR: i32 = libc::ELOOP;
#[cfg(windows)]
const LINK_LOOP_ERROR: i32 = windows_sys::Win32::Foundation::ERROR_CANT_RESOLVE_FILENAME as i32;

/// A native link loop and an exhausted policy hop budget get the same refusal.
#[doc(hidden)]
pub fn is_link_loop(error: &io::Error) -> bool {
    error.raw_os_error() == Some(LINK_LOOP_ERROR)
}

/// Canonicalize an existing path without letting the platform follow more
/// links than the policy allows for a missing path.
#[doc(hidden)]
pub fn canonicalize_with_link_budget(path: &Path) -> io::Result<PathBuf> {
    refuse_withheld(path)?;
    let canonical = path.canonicalize()?;
    check_canonical_links(path, &canonical, &mut |_| {})?;
    Ok(canonical)
}

/// Leave a network folder alone that the current call may not touch. The
/// identity of such a path is its text (see [`policy_path`]).
fn refuse_withheld(path: &Path) -> io::Result<()> {
    if crate::network_share::withheld(path) {
        return Err(crate::network_share::withheld_error());
    }
    Ok(())
}

fn check_canonical_links(
    path: &Path,
    canonical: &Path,
    visit: &mut impl FnMut(&Path),
) -> io::Result<()> {
    if canonical == path
        || (cfg!(windows)
            && normalize_path(canonical) == normalize_path(path)
            && !path.components().any(|part| part == Component::ParentDir))
    {
        return Ok(());
    }
    walk_link_path(path, visit).map(|_| ())
}

/// `path` as a read would reach it, even when a link points at a missing
/// target. Do not return an identity for a loop or a chain past the hop budget.
fn resolve_through_links(
    path: &Path,
    visit: &mut impl FnMut(&Path),
) -> io::Result<(PathBuf, bool)> {
    match path.canonicalize() {
        Ok(canonical) => {
            check_canonical_links(path, &canonical, visit)?;
            Ok((canonical, true))
        }
        Err(error) if is_link_loop(&error) => Err(error),
        Err(_) => walk_link_path(path, visit).map(|resolved| (resolved, false)),
    }
}

fn walk_link_path(path: &Path, visit: &mut impl FnMut(&Path)) -> io::Result<PathBuf> {
    let mut resolved = PathBuf::new();
    let mut hops = MAX_LINK_HOPS;
    resolve_link_components(path, &mut resolved, &mut hops, visit)?;
    Ok(resolved)
}

fn resolve_link_components(
    path: &Path,
    resolved: &mut PathBuf,
    hops: &mut usize,
    visit: &mut impl FnMut(&Path),
) -> io::Result<()> {
    // Resolve links before processing `..`: it names the parent of the
    // target, not the directory holding the link.
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                if let Ok(target) = std::fs::read_link(&resolved) {
                    *hops = hops
                        .checked_sub(1)
                        .ok_or_else(|| io::Error::from_raw_os_error(LINK_LOOP_ERROR))?;
                    visit(resolved);
                    resolved.pop();
                    resolve_link_components(&target, resolved, hops, visit)?;
                } else {
                    match resolved.canonicalize() {
                        Ok(canonical) => *resolved = canonical,
                        Err(error) if is_link_loop(&error) => return Err(error),
                        Err(_) => {}
                    }
                }
            }
        }
    }
    Ok(())
}

/// Resolve the identity for an access check that must refuse a link loop.
#[doc(hidden)]
pub fn try_policy_path(path: &Path) -> io::Result<PathBuf> {
    refuse_withheld(path)?;
    record_resolution(path);
    resolve_through_links(&absolute_policy_path(path), &mut |_| {})
        .map(|(target, _)| fold(normalize_path(&target)))
}

fn record_resolution(_path: &Path) {
    #[cfg(any(test, feature = "test-support"))]
    path_probe::record(path_probe::Kind::Resolve, _path);
    #[cfg(all(any(test, feature = "test-support"), unix))]
    crate::bounded_io::stall_running_helper_if_requested(_path);
}

/// A read's target (keeping any Windows verbatim prefix) and the links it traverses.
/// Each link location has its parent resolved, but not the entry itself.
#[doc(hidden)]
pub struct ReadPathResolution {
    pub target: PathBuf,
    pub canonical: bool,
    pub links: Vec<PathBuf>,
}

#[doc(hidden)]
pub fn resolve_read_path(path: &Path) -> io::Result<ReadPathResolution> {
    refuse_withheld(path)?;
    record_resolution(path);
    let mut links = Vec::new();
    let (target, canonical) =
        resolve_through_links(&absolute_policy_path(path), &mut |location| {
            links.push(fold(normalize_path(location)));
        })?;
    Ok(ReadPathResolution {
        target: fold(target),
        canonical,
        links,
    })
}

/// Collect link locations when the caller already has the result of `fs::canonicalize`.
#[doc(hidden)]
pub fn canonical_link_locations(path: &Path, canonical: &Path) -> io::Result<Vec<PathBuf>> {
    let mut links = Vec::new();
    check_canonical_links(path, canonical, &mut |location| {
        links.push(normalize_path(location));
    })?;
    Ok(links)
}

fn absolute_policy_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod path_probe {
    use super::Path;
    use std::cell::RefCell;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Kind {
        Resolve,
        SqliteFloor,
    }

    type Probe = Box<dyn Fn(Kind, &Path)>;
    thread_local! {
        static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
    }

    pub fn capture<T>(probe: impl Fn(Kind, &Path) + 'static, work: impl FnOnce() -> T) -> T {
        struct Restore(Option<Probe>);
        impl Drop for Restore {
            fn drop(&mut self) {
                PROBE.with(|slot| *slot.borrow_mut() = self.0.take());
            }
        }
        let _restore = Restore(PROBE.with(|slot| slot.replace(Some(Box::new(probe)))));
        work()
    }

    pub fn record(kind: Kind, path: &Path) {
        PROBE.with(|slot| {
            if let Some(probe) = slot.borrow().as_ref() {
                probe(kind, path);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_tail_keeps_identity_of_existing_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing").join("leaf");
        // `policy_path` returns the normalized form (no Windows verbatim
        // `\\?\` prefix), so compare against the normalized ancestor.
        let ancestor = crate::path_identity::normalize_path(&dir.path().canonicalize().unwrap());
        assert_eq!(policy_path(&missing), ancestor.join("missing").join("leaf"));
    }

    #[test]
    fn many_paths_resolve_to_what_each_resolves_to_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("real/inner")).unwrap();
        std::fs::write(root.join("real/file"), "x").unwrap();
        let mut paths: Vec<_> = [
            "real",
            "real/file",
            "real/none",
            "real/inner/none/deeper",
            "none",
            "none/deeper/leaf",
            "real/inner/../file",
            "none/../real/none",
            "real/file/below",
            "real/file/below/deeper/leaf",
            "none/deeper/still/leaf",
            "none/deeper/../other/leaf",
            "real/none/two/three",
        ]
        .map(|path| root.join(path))
        .into();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(root.join("real"), root.join("link")).unwrap();
            symlink(root.join("real/file"), root.join("file-link")).unwrap();
            symlink(root.join("nowhere"), root.join("dangling")).unwrap();
            symlink("loop", root.join("loop")).unwrap();
            paths.extend(
                [
                    "link",
                    "link/none",
                    "link/file",
                    "link/../none",
                    "file-link",
                    "dangling",
                    "dangling/none",
                    "loop",
                    "loop/none",
                    "link/none/deeper/leaf",
                    "dangling/none/deeper/leaf",
                    "loop/none/deeper/leaf",
                ]
                .map(|path| root.join(path)),
            );
        }
        paths.extend([
            "relative/none".into(),
            root.ancestors().last().unwrap().into(),
        ]);
        let mut together = PolicyPaths::default();
        for path in paths.iter().chain(paths.iter().rev()) {
            assert_eq!(together.resolve(path), policy_path(path), "{path:?}");
        }
        assert_eq!(
            together.entry(&root.join("link")).unwrap(),
            policy_path(root).join("link")
        );
    }

    #[test]
    fn saved_permissions_compare_whole_names_and_ignore_case_only_on_windows() {
        let folder = Path::new(if cfg!(windows) { r"C:\Work" } else { "/Work" });
        assert!(permission_reaches(folder, folder));
        assert!(permission_reaches(&folder.join("a/b"), folder));
        assert!(same_permission_path(folder, folder));
        assert!(!same_permission_path(&folder.join("a"), folder));
        let beside = folder.with_file_name("Work2");
        assert!(!permission_reaches(&beside, folder));
        assert!(!permission_reaches(folder, &folder.join("a")));

        let other_case = folder.with_file_name("wORK").join("A");
        assert_eq!(permission_reaches(&other_case, folder), cfg!(windows));
        assert_eq!(
            same_permission_path(&other_case, &folder.join("a")),
            cfg!(windows)
        );
        assert!(!permission_reaches(&folder.with_file_name("wORK2"), folder));
    }

    #[cfg(windows)]
    #[test]
    fn protected_names_match_every_name_that_opens_the_file() {
        let key = Path::new(r"C:\Users\zoe\.ssh\Key.txt");
        for path in [
            r"C:\Users\zoe\.ssh\key.TXT",
            r"C:\Users\zoe\.ssh\Key.txt::$DATA",
            r"C:\Users\zoe\.ssh\Key.txt:notes",
            r"C:\Users\zoe\.ssh\Key.txt. .",
            r"C:\Users\zoe\.ssh.\Key.txt",
        ] {
            assert!(contains_resolved(Path::new(path), key), "{path}");
        }
        for path in [
            r"C:\Users\zoe\.ssh\Key.txt2",
            r"C:\Users\zoe\.ssh\Key",
            r"C:\Users\zoe\ssh\Key.txt",
        ] {
            assert!(!contains_resolved(Path::new(path), key), "{path}");
        }
        // A saved permission reaches only the name it was given for.
        assert!(!same_permission_path(
            Path::new(r"C:\Users\zoe\.ssh\Key.txt:notes"),
            key
        ));
    }

    #[cfg(windows)]
    #[test]
    fn saved_permissions_compare_shares_and_letters_beyond_ascii() {
        let share = Path::new(r"\\server\share\Übung");
        assert!(permission_reaches(
            Path::new(r"\\SERVER\Share\übung\a.txt"),
            share
        ));
        for other in [
            r"\\server\share2\Übung\a.txt",
            r"\\server2\share\Übung\a.txt",
            r"C:\share\Übung\a.txt",
        ] {
            assert!(!permission_reaches(Path::new(other), share), "{other}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_resolution_records_each_link_before_following_it() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("public.rs"), "").unwrap();
        symlink("sub/middle", root.join("first")).unwrap();
        symlink("..", root.join("sub/middle")).unwrap();

        assert!(resolve_read_path(&root.join("public.rs"))
            .unwrap()
            .links
            .is_empty());
        for (name, exists) in [("public.rs", true), ("absent.rs", false)] {
            let resolution = resolve_read_path(&root.join("first").join(name)).unwrap();
            assert_eq!(resolution.canonical, exists);
            assert_eq!(resolution.target, root.join(name));
            assert_eq!(
                resolution.links,
                [root.join("first"), root.join("sub/middle")]
            );
        }
    }

    #[test]
    fn bounded_scope_restores_outer_scope_after_unwind() {
        let progress = std::sync::Arc::new(std::sync::Mutex::new(PathBuf::new()));
        with_bounded_policy_paths(progress, || {
            let outer = BOUNDED_POLICY_PATHS.with(|slot| slot.borrow().clone().unwrap());
            let _ = std::panic::catch_unwind(|| {
                with_bounded_policy_paths(Default::default(), || panic!("unwind nested scope"))
                    .unwrap();
            });
            assert!(BOUNDED_POLICY_PATHS
                .with(|slot| std::rc::Rc::ptr_eq(slot.borrow().as_ref().unwrap(), &outer)));
        })
        .unwrap();
        assert!(BOUNDED_POLICY_PATHS.with(|slot| slot.borrow().is_none()));
    }
}

/// Compare resolved identities without probing the filesystem.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn contains_resolved(path: &Path, prefix: &Path) -> bool {
    path.starts_with(prefix)
}

#[cfg(windows)]
pub fn contains_resolved(path: &Path, prefix: &Path) -> bool {
    let path = crate::path_identity::normalize_path(path);
    let prefix = crate::path_identity::normalize_path(prefix);
    let mut components = path.components();
    prefix.components().all(|expected| {
        let Some(actual) = components.next() else {
            return false;
        };
        // An unclear answer matches a protected name: this comparison only
        // ever refuses access.
        same_name_ignoring_case(&opened_name(actual), expected.as_os_str()).unwrap_or(true)
    })
}

/// The name of the file that Windows opens for one path component: without a
/// data stream (`key.txt::$DATA` is `key.txt`) and without the dots and spaces
/// it drops at the end.
#[cfg(windows)]
fn opened_name(component: Component<'_>) -> std::borrow::Cow<'_, std::ffi::OsStr> {
    use std::borrow::Cow;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let Component::Normal(name) = component else {
        return Cow::Borrowed(component.as_os_str());
    };
    let wide = name.encode_wide().collect::<Vec<_>>();
    let stream = wide.iter().position(|unit| *unit == u16::from(b':'));
    let end = stream.unwrap_or(wide.len());
    let kept = wide[..end]
        .iter()
        .rposition(|unit| ![u16::from(b'.'), u16::from(b' ')].contains(unit))
        .map_or(0, |last| last + 1);
    if kept == wide.len() {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(std::ffi::OsString::from_wide(&wide[..kept]))
    }
}

/// Whether Windows takes two path components for the same name, or `None`
/// when it can't tell.
#[cfg(windows)]
fn same_name_ignoring_case(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> Option<bool> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        #[link_name = "CompareStringOrdinal"]
        fn compare_string_ordinal(
            left: *const u16,
            left_len: i32,
            right: *const u16,
            right_len: i32,
            ignore_case: i32,
        ) -> i32;
    }
    if left == right {
        return Some(true);
    }
    let left = left.encode_wide().collect::<Vec<_>>();
    let right = right.encode_wide().collect::<Vec<_>>();
    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
    else {
        return Some(false);
    };
    // Both UTF-16 buffers stay alive for the call, and the lengths are checked.
    match unsafe { compare_string_ordinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) } {
        0 => None,
        order => Some(order == 2),
    }
}

/// Whether a saved permission for the folder `folder` reaches `path`. Both are
/// policy paths. Letter case doesn't count on Windows, where a name that
/// doesn't exist yet, or a folder renamed since, can be spelled differently
/// from the saved one. An unclear answer reaches nothing.
pub fn permission_reaches(path: &Path, folder: &Path) -> bool {
    #[cfg(windows)]
    if !path.starts_with(folder) {
        let mut components = path.components();
        return folder.components().all(|expected| {
            components.next().is_some_and(|actual| {
                same_name_ignoring_case(actual.as_os_str(), expected.as_os_str()) == Some(true)
            })
        });
    }
    path.starts_with(folder)
}

/// Whether two policy paths name the same place for a saved permission, by
/// the rules of [`permission_reaches`].
pub fn same_permission_path(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    return permission_reaches(left, right)
        && left.components().count() == right.components().count();
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Compare an advertised path with its freshly resolved identity. Do not
/// resolve the advertised spelling here: a link's own name must not compare
/// equal to a different target just because it now points there.
pub fn advertised_matches_resolved(advertised: &Path, resolved: &Path) -> bool {
    let same = same_permission_path(&normalize_path(advertised), resolved);
    #[cfg(windows)]
    let same = same
        || crate::windows_path::long_path_spelling(advertised)
            .is_some_and(|spelling| same_permission_path(&normalize_path(&spelling), resolved));
    same
}

#[cfg(target_os = "macos")]
pub fn contains_resolved(path: &Path, prefix: &Path) -> bool {
    use std::ffi::c_void;
    use std::os::unix::ffi::OsStrExt;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "CFStringCreateWithCharacters"]
        fn create_string(allocator: *const c_void, chars: *const u16, len: isize) -> *const c_void;
        #[link_name = "CFStringCompare"]
        fn compare_strings(left: *const c_void, right: *const c_void, options: usize) -> isize;
        #[link_name = "CFRelease"]
        fn release(value: *const c_void);
    }

    // Protected names include case and Unicode decomposition aliases on macOS.
    // Use these comparisons only to deny access, never to widen roots or grants.
    let mut components = path.components();
    prefix.components().all(|expected| {
        let Some(actual) = components.next() else {
            return false;
        };
        let (Some(left), Some(right)) =
            (actual.as_os_str().to_str(), expected.as_os_str().to_str())
        else {
            return actual
                .as_os_str()
                .as_bytes()
                .eq_ignore_ascii_case(expected.as_os_str().as_bytes());
        };
        // Search checks each found file against every protected name. Plain
        // letters have no other spelling than their case.
        if left.is_ascii() && right.is_ascii() {
            return left.eq_ignore_ascii_case(right);
        }
        let left = left.encode_utf16().collect::<Vec<_>>();
        let right = right.encode_utf16().collect::<Vec<_>>();
        // The buffers live through string creation. Every created CF string is
        // released, and allocation failure conservatively matches a protected name.
        unsafe {
            let left = create_string(std::ptr::null(), left.as_ptr(), left.len() as isize);
            let right = create_string(std::ptr::null(), right.as_ptr(), right.len() as isize);
            // Ignore case and treat different Unicode decompositions of a letter as equal.
            let equal =
                left.is_null() || right.is_null() || compare_strings(left, right, 1 | 16) == 0;
            if !left.is_null() {
                release(left);
            }
            if !right.is_null() {
                release(right);
            }
            equal
        }
    })
}
