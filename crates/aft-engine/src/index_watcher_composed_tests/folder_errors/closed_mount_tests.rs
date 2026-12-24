//! A folder below the root refuses a look at itself while its parent is open,
//! as the FUSE mount of another user does. The parent of such a folder stays on
//! the backend's list of folders to watch again.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::{context, drain_watcher_events_bounded, start_watcher, watcher_unavailable};

/// The folder that the functions below refuse. Permission bits cannot make such
/// a folder and a test cannot mount one, so the functions replace those of the
/// C library in this test binary. All other paths go to the system as before.
static CLOSED_MOUNT: OnceLock<PathBuf> = OnceLock::new();

/// # Safety
///
/// `path` is null or points to a string that ends with a zero byte.
unsafe fn refused(path: *const c_char) -> bool {
    let Some(mount) = CLOSED_MOUNT.get().filter(|_| !path.is_null()) else {
        return false;
    };
    let path = Path::new(OsStr::from_bytes(CStr::from_ptr(path).to_bytes()));
    let refused = path.starts_with(mount);
    if refused {
        *libc::__errno_location() = libc::EACCES;
    }
    refused
}

#[no_mangle]
unsafe extern "C" fn statx(
    directory: c_int,
    path: *const c_char,
    flags: c_int,
    mask: c_uint,
    out: *mut c_void,
) -> c_int {
    if refused(path) {
        return -1;
    }
    libc::syscall(libc::SYS_statx, directory, path, flags, mask, out) as c_int
}

#[no_mangle]
unsafe extern "C" fn inotify_add_watch(fd: c_int, path: *const c_char, mask: u32) -> c_int {
    if refused(path) {
        return -1;
    }
    libc::syscall(libc::SYS_inotify_add_watch, fd, path, mask) as c_int
}

/// Runs the backend, the filter and the drain together. One change of the
/// root's permissions must not start rebuilds of the watches without end.
#[test]
fn one_event_does_not_start_endless_rebuilds_beside_a_closed_mount() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let mount = root.join("mount");
    std::fs::create_dir(&mount).unwrap();
    let package = root.join("package");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(package.join(".gitignore"), "build/\n").unwrap();
    std::fs::write(package.join("lib.rs"), "fn f() {}\n").unwrap();
    CLOSED_MOUNT.set(mount.clone()).unwrap();
    let look = std::fs::symlink_metadata(&mount).unwrap_err();
    assert_eq!(look.kind(), std::io::ErrorKind::PermissionDenied);

    let ctx = context(&root);
    ctx.rebuild_gitignore();
    start_watcher(&ctx, &root, None);
    let generation = ctx.gitignore_generation();
    let drain_for = |time: Duration| {
        let before = generation.load(Ordering::SeqCst);
        let until = Instant::now() + time;
        while Instant::now() < until {
            drain_watcher_events_bounded(&ctx, usize::MAX);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!watcher_unavailable(&ctx));
        generation.load(Ordering::SeqCst) - before
    };
    drain_for(Duration::from_secs(3));
    let permissions = std::fs::metadata(&root).unwrap().permissions();
    std::fs::set_permissions(&root, permissions).unwrap();
    // AFT may read the ignore rules again once when it handles that event.
    drain_for(Duration::from_secs(3));
    let _ = ctx.take_classified_watcher_forwards_for_test();
    let rebuilds = drain_for(Duration::from_secs(5));
    let changes = ctx.take_classified_watcher_forwards_for_test();
    assert_eq!(rebuilds, 0, "nothing changed; reported: {changes:?}");
    assert!(changes.is_empty(), "{changes:?}");
}
