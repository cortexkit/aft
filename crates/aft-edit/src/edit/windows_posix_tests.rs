use super::super::atomic_write_source;
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::ERROR_DELETE_PENDING;

fn with_fault<T>(fault: Fault, f: impl FnOnce() -> T) -> T {
    struct Reset(Fault);
    impl Drop for Reset {
        fn drop(&mut self) {
            FAULT.set(self.0);
        }
    }
    let _reset = Reset(FAULT.replace(fault));
    f()
}

fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.txt");
    std::fs::write(&path, b"original").unwrap();
    (dir, path)
}

fn assert_no_temporary(dir: &Path) {
    let entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, [std::ffi::OsString::from("source.txt")]);
}

fn short_name(path: &Path) -> std::ffi::OsString {
    use std::os::windows::ffi::OsStringExt;
    let mut found: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let handle = unsafe { FindFirstFileW(wide(path).as_ptr(), &mut found) };
    assert_ne!(
        handle,
        INVALID_HANDLE_VALUE,
        "{}",
        std::io::Error::last_os_error()
    );
    let _handle = FindHandle(handle);
    let end = found
        .cAlternateFileName
        .iter()
        .position(|c| *c == 0)
        .unwrap();
    std::ffi::OsString::from_wide(&found.cAlternateFileName[..end])
}

#[test]
fn windows_posix_atomic_short_name_is_regenerated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("windows_replace.rs");
    std::fs::write(&path, b"original").unwrap();
    let had_short_name = !short_name(&path).is_empty();
    let old = information(&File::open(&path).unwrap()).unwrap();

    let outcome = atomic_write_source(&path, b"edited").unwrap();

    assert_eq!(outcome.mode, crate::edit::SourceWriteMode::Replaced);
    assert_eq!(LAST_METHOD.get(), Some(Method::PosixRename));
    assert!(outcome.warnings.is_empty());
    let new = information(&File::open(&path).unwrap()).unwrap();
    assert_ne!(
        (old.nFileIndexHigh, old.nFileIndexLow),
        (new.nFileIndexHigh, new.nFileIndexLow)
    );
    let regenerated = short_name(&path);
    // Some volumes do not generate short-name (8.3) aliases. Replacement must
    // still be atomic there; where aliases exist, the new one must read the edit.
    assert!(!had_short_name || !regenerated.is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), b"edited");
    if !regenerated.is_empty() {
        assert_eq!(
            std::fs::read(path.with_file_name(regenerated)).unwrap(),
            b"edited"
        );
    }
}

#[test]
fn windows_posix_atomic_zone_identifier_and_named_streams_preserve_bytes() {
    use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
    for clear_archive in [false, true] {
        let (dir, path) = fixture();
        let streams: [(&str, &[u8]); 3] = [
            (
                "Zone.Identifier",
                b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://example.test/source\r\n",
            ),
            ("private-é", &[0, 255, 128, b'x', 0]),
            ("empty", b""),
        ];
        for (name, bytes) in streams {
            std::fs::write(path.with_file_name(format!("source.txt:{name}")), bytes).unwrap();
        }
        if clear_archive {
            assert_ne!(
                unsafe { SetFileAttributesW(wide(&path).as_ptr(), FILE_ATTRIBUTE_NORMAL) },
                0
            );
        }
        let old = information(&File::open(&path).unwrap()).unwrap();

        let outcome = atomic_write_source(&path, b"edited").unwrap();

        assert_eq!(outcome.mode, crate::edit::SourceWriteMode::Replaced);
        assert_eq!(LAST_METHOD.get(), Some(Method::PosixRename));
        assert!(outcome.warnings.is_empty());
        let new = information(&File::open(&path).unwrap()).unwrap();
        assert_ne!(
            (old.nFileIndexHigh, old.nFileIndexLow),
            (new.nFileIndexHigh, new.nFileIndexLow)
        );
        for (name, bytes) in streams {
            assert_eq!(
                std::fs::read(path.with_file_name(format!("source.txt:{name}"))).unwrap(),
                bytes
            );
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"edited");
        assert_no_temporary(dir.path());
    }
}

fn assert_fallback(fault: Fault, method: Method) {
    let (dir, path) = fixture();
    // Prove this volume and fixture can reach the fast path before forcing a guard.
    atomic_write_source(&path, b"control").unwrap();
    assert_eq!(
        LAST_METHOD.get(),
        Some(Method::PosixRename),
        "{}",
        LAST_REASON.with(|r| r.borrow().clone())
    );
    let outcome = with_fault(fault, || atomic_write_source(&path, b"edited")).unwrap();
    assert_eq!(LAST_METHOD.get(), Some(method), "fault={fault:?}");
    if method == Method::InPlace {
        assert_eq!(outcome.warnings, ["non_atomic_windows_write: atomic replacement is unavailable for this file; saved in place without removing its name. Concurrent readers may see incomplete contents."]);
    } else {
        assert!(outcome.warnings.is_empty());
    }
    assert_eq!(std::fs::read(path).unwrap(), b"edited");
    assert_no_temporary(dir.path());
}

#[test]
fn windows_posix_owner_mismatch_falls_back() {
    assert_fallback(Fault::OwnerMismatch, Method::InPlace);
}

#[test]
fn windows_posix_invalid_stream_description_falls_back() {
    assert_fallback(Fault::InvalidStreamName, Method::InPlace);
}

#[test]
fn windows_posix_stream_copy_failure_preserves_bytes_and_exact_warning() {
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_WRITE};
    let (dir, path) = fixture();
    let stream = path.with_file_name("source.txt:Zone.Identifier");
    let bytes = b"[ZoneTransfer]\r\nZoneId=3\r\n";
    std::fs::write(&stream, bytes).unwrap();
    let old = information(&File::open(&path).unwrap()).unwrap();
    // Sharing is per stream. Deny reads of the named stream while leaving the unnamed
    // stream writable and allowing delete access, so only stream copying fails.
    let held = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(&stream)
        .unwrap();
    assert_eq!(
        File::open(&stream).unwrap_err().raw_os_error(),
        Some(ERROR_SHARING_VIOLATION as i32)
    );
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    LAST_METHOD.set(None);

    let outcome = atomic_write_source(&path, b"edited").unwrap();

    assert_eq!(outcome.mode, crate::edit::SourceWriteMode::InPlace);
    assert_eq!(LAST_METHOD.get(), Some(Method::InPlace));
    let reason = LAST_REASON.with(|r| r.borrow().clone());
    assert!(
        reason.starts_with("copying named stream :Zone.Identifier:$DATA:"),
        "{reason}"
    );
    assert!(reason.contains("os error 32"), "{reason}");
    assert_eq!(outcome.warnings.len(), 1);
    assert_eq!(outcome.warnings[0].as_bytes(), b"non_atomic_windows_write: atomic replacement is unavailable for this file; saved in place without removing its name. Concurrent readers may see incomplete contents.");
    let new = information(&File::open(&path).unwrap()).unwrap();
    assert_eq!(
        (old.nFileIndexHigh, old.nFileIndexLow),
        (new.nFileIndexHigh, new.nFileIndexLow)
    );
    drop(held);
    assert_eq!(std::fs::read(&stream).unwrap(), bytes);
    assert_eq!(std::fs::read(&path).unwrap(), b"edited");
    assert_no_temporary(dir.path());
}

#[test]
fn windows_posix_unknown_checks_fall_back() {
    for fault in [
        Fault::OwnerUnknown,
        Fault::StreamsUnknown,
        Fault::LinksUnknown,
        Fault::MetadataUnknown,
    ] {
        assert_fallback(fault, Method::InPlace);
    }
}

#[test]
fn windows_posix_dacl_mismatch_falls_back() {
    assert_fallback(Fault::DaclMismatch, Method::InPlace);
}

#[test]
fn windows_posix_link_count_guard_falls_back() {
    assert_fallback(Fault::LinksUnknown, Method::InPlace);
}

#[test]
fn windows_posix_unsupported_volume_falls_back() {
    for code in [
        ERROR_NOT_SUPPORTED,
        ERROR_INVALID_PARAMETER,
        ERROR_INVALID_FUNCTION,
    ] {
        assert_fallback(Fault::Rename(code), Method::MoveFile);
        // The benchmark's unsupported-filesystem counter reads this prefix.
        let reason = LAST_REASON.with(|reason| reason.borrow().clone());
        assert!(
            reason.starts_with("rename unsupported:"),
            "{code}: {reason}"
        );
    }
}

#[test]
fn windows_posix_rename_constraints_fall_back() {
    for code in [
        ERROR_ACCESS_DENIED,
        ERROR_SHARING_VIOLATION,
        ERROR_LOCK_VIOLATION,
        ERROR_USER_MAPPED_FILE,
    ] {
        assert_fallback(Fault::Rename(code), Method::MoveFile);
        // Per-file refusals must not count as unsupported filesystems.
        let reason = LAST_REASON.with(|reason| reason.borrow().clone());
        assert!(reason.starts_with("rename failed:"), "{code}: {reason}");
    }
}

#[test]
fn windows_posix_failed_rename_keeps_original_and_removes_temp() {
    use windows_sys::Win32::Foundation::{
        ERROR_CRC, ERROR_DISK_FULL, ERROR_IO_DEVICE, ERROR_PATH_NOT_FOUND, ERROR_WRITE_FAULT,
    };

    for code in [
        ERROR_FILE_NOT_FOUND,
        ERROR_PATH_NOT_FOUND,
        ERROR_DISK_FULL,
        ERROR_CRC,
        ERROR_IO_DEVICE,
        ERROR_WRITE_FAULT,
    ] {
        let (dir, path) = fixture();
        let error = with_fault(Fault::Rename(code), || {
            atomic_write_source(&path, b"edited")
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(code as i32));
        assert_eq!(LAST_METHOD.get(), Some(Method::PosixRename));
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        assert_no_temporary(dir.path());
    }
}

#[test]
fn windows_posix_read_only_still_refuses_write() {
    let (dir, path) = fixture();
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&path, permissions.clone()).unwrap();
    assert!(atomic_write_source(&path, b"edited").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"original");
    assert!(std::fs::metadata(&path).unwrap().permissions().readonly());
    assert_no_temporary(dir.path());
    permissions.set_readonly(false);
    std::fs::set_permissions(&path, permissions).unwrap();
}

#[test]
fn windows_posix_legacy_failure_keeps_original_name_and_bytes() {
    let (dir, path) = fixture();
    let missing = dir.path().join("missing.txt");

    assert_eq!(
        move_file(&path, &missing, "missing replacement")
            .unwrap_err()
            .raw_os_error(),
        Some(ERROR_FILE_NOT_FOUND as i32)
    );

    assert_eq!(std::fs::read(&path).unwrap(), b"original");
    assert_no_temporary(dir.path());
}

fn set_times(file: &File, creation: u64, access: u64, write: u64) {
    use windows_sys::Win32::Foundation::FILETIME;
    fn ft(value: u64) -> FILETIME {
        FILETIME {
            dwLowDateTime: value as u32,
            dwHighDateTime: (value >> 32) as u32,
        }
    }
    // SAFETY: all three FILETIMEs and the writable handle outlive the call.
    assert_ne!(
        unsafe {
            SetFileTime(
                file.as_raw_handle() as _,
                &ft(creation),
                &ft(access),
                &ft(write),
            )
        },
        0
    );
}

#[test]
fn windows_posix_verbatim_destination_is_supported() {
    let (dir, path) = fixture();
    let verbatim = std::fs::canonicalize(&path).unwrap();
    assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));
    atomic_write_source(&verbatim, b"edited").unwrap();
    assert_eq!(LAST_METHOD.get(), Some(Method::PosixRename));
    assert_eq!(std::fs::read(&path).unwrap(), b"edited");
    assert_no_temporary(dir.path());
}

#[test]
fn windows_posix_verbatim_trailing_space_preserves_neighbor() {
    let dir = tempfile::tempdir().unwrap();
    let parent = std::fs::canonicalize(dir.path()).unwrap();
    let destination = parent.join("source.txt ");
    let neighbor = parent.join("source.txt");
    std::fs::write(&destination, b"original").unwrap();
    std::fs::write(&neighbor, b"neighbor").unwrap();

    atomic_write_source(&destination, b"edited").unwrap();

    assert_eq!(std::fs::read(&neighbor).unwrap(), b"neighbor");
    assert_eq!(std::fs::read(&destination).unwrap(), b"edited");
    assert_eq!(LAST_METHOD.get(), Some(Method::InPlace));
    assert!(
        LAST_REASON.with(|r| r.borrow().contains("verbatim")),
        "{}",
        LAST_REASON.with(|r| r.borrow().clone())
    );
    assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 2);
}

#[test]
fn windows_posix_open_without_delete_sharing_saves_in_place() {
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    let (dir, path) = fixture();
    atomic_write_source(&path, b"control").unwrap();
    assert_eq!(LAST_METHOD.get(), Some(Method::PosixRename));
    FALLBACK_COUNTS.with(|counts| counts.borrow_mut().clear());
    let held = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&path)
        .unwrap();

    atomic_write_source(&path, b"edited").unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), b"edited");
    assert_eq!(LAST_METHOD.get(), Some(Method::InPlace));
    assert!(FALLBACK_COUNTS.with(|counts| counts
        .borrow()
        .keys()
        .any(|reason| reason.contains("rename failed"))));
    assert_no_temporary(dir.path());
    drop(held);
}

#[test]
fn windows_posix_verbatim_name_conversion_rejects_normalization() {
    let long_path = format!(r"\\?\C:\{}\source.txt", ["segment"; 36].join(r"\"));
    assert!(rename_name(Path::new(&long_path)).is_err());
    for path in [
        r"\\?\C:\normal\source.txt ",
        r"\\?\C:\normal\source.txt.",
        r"\\?\C:\parent.\source.txt",
        r"\\?\C:\parent \source.txt",
        r"\\?\C:\normal\CON",
        r"\\?\C:\normal\con.txt",
        r"\\?\C:\normal\CON .txt",
        r"\\?\C:\normal\PRN",
        r"\\?\C:\normal\AUX.txt",
        r"\\?\C:\normal\NUL",
        r"\\?\C:\normal\COM1.txt",
        r"\\?\C:\normal\LPT9",
        r"\\?\C:\normal\COM¹",
        r"\\?\C:\normal\lpt².txt",
        r"\\?\C:\normal\COM³",
        r"\\?\C:\normal\CONIN$",
        r"\\?\C:\normal\CONOUT$",
        r"\\?\C:\normal\source.txt:stream",
        r"\\?\C:\normal\file/name.txt",
        r"\\?\C:\normal\file?name.txt",
        r"\\?\C:\normal\file\..\source.txt",
        r"\\?\C:\normal\.\source.txt",
        r"\\?\C:\normal\\source.txt",
        "\\\\?\\C:\\normal\\file\u{1}.txt",
        r"\\?\UNC\server\share\parent.\source.txt",
        r"\\?\UNC\server\share \source.txt",
    ] {
        assert!(rename_name(Path::new(path)).is_err(), "{path:?}");
    }
    for path in [
        r"\\?\C:\normal\source.txt",
        r"\\?\C:\normal\COM10.txt",
        r"\\?\C:\normal\CONSOLE.txt",
        r"\\?\C:\normal\日本語.txt",
        r"\\?\UNC\server\share\normal\source.txt",
    ] {
        assert!(rename_name(Path::new(path)).is_ok(), "{path:?}");
    }
}

#[test]
fn windows_posix_rename_path_alignment_preserves_content() {
    let dir = tempfile::tempdir().unwrap();
    // Exercise every alignment of the counted UTF-16 name within the u64
    // buffer; success must not depend on zero-filled allocator padding.
    for length in 1..=8 {
        let path = dir.path().join(format!("{}.txt", "a".repeat(length)));
        std::fs::write(&path, b"old\n").unwrap();
        atomic_write_source(&path, b"new\n").unwrap();
        assert_eq!(LAST_METHOD.get(), Some(Method::PosixRename));
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n", "{path:?}");
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 8);
}

#[test]
fn windows_posix_metadata_matches_replace_file() {
    use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
    fn stamp(info: &BY_HANDLE_FILE_INFORMATION) -> (u32, u64, u64, u64) {
        use windows_sys::Win32::Foundation::FILETIME;
        fn t(ft: &FILETIME) -> u64 {
            ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
        }
        (
            info.dwFileAttributes,
            t(&info.ftCreationTime),
            t(&info.ftLastAccessTime),
            t(&info.ftLastWriteTime),
        )
    }
    let mut snapshots = Vec::new();
    for guarded in [false, true] {
        let (dir, path) = fixture();
        let attributes = information(&File::open(&path).unwrap())
            .unwrap()
            .dwFileAttributes;
        let temp = dir.path().join("new.txt");
        let original = OpenOptions::new()
            .write(true)
            .read(true)
            .open(&path)
            .unwrap();
        set_times(
            &original,
            132000000000000000,
            132000000010000000,
            132000000020000000,
        );
        drop(original);
        // Keep the folder's inherited attributes on both files. Forcing only the
        // original to ARCHIVE drops NOT_CONTENT_INDEXED in some temp folders and
        // tests an eligibility refusal instead of replacement metadata parity.
        assert_ne!(
            unsafe { SetFileAttributesW(wide(&path).as_ptr(), attributes,) },
            0
        );
        std::fs::write(&temp, b"edited").unwrap();
        super::super::windows_dacl::copy_protected(&path, &temp).unwrap();
        let file = OpenOptions::new().write(true).open(&temp).unwrap();
        set_times(
            &file,
            133000000000000000,
            133000000010000000,
            133000000020000000,
        );
        drop(file);
        assert_ne!(
            unsafe { SetFileAttributesW(wide(&temp).as_ptr(), attributes,) },
            0
        );
        let dacl_copy = dir.path().join("acl.txt");
        std::fs::write(&dacl_copy, b"").unwrap();
        super::super::windows_dacl::copy_protected(&path, &dacl_copy).unwrap();
        if guarded {
            let original_attributes = information(&File::open(&path).unwrap())
                .unwrap()
                .dwFileAttributes;
            let replacement_attributes = information(&File::open(&temp).unwrap())
                .unwrap()
                .dwFileAttributes;
            assert!(
                replace(&path, &temp).unwrap(),
                "method={:?}, reason={}, original attributes={original_attributes:#x}, replacement attributes={replacement_attributes:#x}, fixture={}",
                LAST_METHOD.get(),
                LAST_REASON.with(|reason| reason.borrow().clone()),
                dir.path().display(),
            );
            assert_eq!(LAST_METHOD.get(), Some(Method::PosixRename));
        } else {
            use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
            // Compare with the historical metadata contract without using
            // ReplaceFileW on any production replacement path.
            assert_ne!(
                unsafe {
                    ReplaceFileW(
                        wide(&path).as_ptr(),
                        wide(&temp).as_ptr(),
                        std::ptr::null(),
                        0,
                        std::ptr::null(),
                        std::ptr::null(),
                    )
                },
                0
            );
        }
        let info = information(&File::open(&path).unwrap()).unwrap();
        assert_eq!(stamp(&info).1, 132000000000000000);
        if guarded {
            assert!(super::super::windows_dacl::matches(&path, &dacl_copy).unwrap());
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"edited");
        assert!(!temp.exists());
        snapshots.push(stamp(&info));
    }
    assert_eq!(
        snapshots[1], snapshots[0],
        "POSIX metadata must match ReplaceFileW"
    );
}

#[test]
fn windows_posix_attributes_survive_metadata_guard_in_place() {
    use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
    let (dir, path) = fixture();
    // Windows sets ARCHIVE when writing. Keep it set in the fixture so exact
    // equality checks metadata preservation rather than write bookkeeping.
    let attributes =
        FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;
    assert_ne!(
        unsafe { SetFileAttributesW(wide(&path).as_ptr(), attributes) },
        0
    );
    let old = information(&File::open(&path).unwrap()).unwrap();

    let outcome = with_fault(Fault::MetadataUnknown, || {
        atomic_write_source(&path, b"edited")
    })
    .unwrap();

    assert_eq!(LAST_METHOD.get(), Some(Method::InPlace));
    assert_eq!(outcome.warnings.len(), 1);
    let new = information(&File::open(&path).unwrap()).unwrap();
    assert_eq!(new.dwFileAttributes, old.dwFileAttributes);
    assert_eq!(
        new.ftCreationTime.dwHighDateTime,
        old.ftCreationTime.dwHighDateTime
    );
    assert_eq!(
        new.ftCreationTime.dwLowDateTime,
        old.ftCreationTime.dwLowDateTime
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"edited");
    assert_no_temporary(dir.path());
}

const POSIX_NAME_GAP_LIMIT: Duration = Duration::from_secs(1);

// On hosted NTFS, traces of successful POSIX replacements showed one racing
// open hit the deleted old file and return ERROR_ACCESS_DENIED. Other opens
// returned ERROR_FILE_NOT_FOUND while the temporary file still had its
// original name and the rename was in progress (sometimes for over 400 ms):
// https://github.com/kunobi-ninja/kunobi-daemon/pull/91
// One hosted Server 2025 CI shard saw 9,095 misses in 55,315 attempts;
// isolated hosted runs saw none in over 3 million attempts with raw and
// AFT writers combined.
// Require whole files on success (including the final contents), more whole
// reads than misses, and recovery within one second of each first missed open.
#[test]
fn windows_posix_concurrent_reader_has_bounded_name_gaps() {
    let (reads, missing, streaks) =
        concurrent_reader_observes_whole_files(Fault::None, Method::PosixRename);
    assert!(
        streaks.all_recovered_within_limit(),
        "not all missed-open streaks ended with a whole read within {POSIX_NAME_GAP_LIMIT:?}"
    );
    assert!(
        reads - missing > missing,
        "reader observed {} whole files and {missing} misses",
        reads - missing,
    );
}

// Without POSIX rename, the name may briefly be unavailable, but every
// successful read must still see the complete old or new contents.
#[test]
fn windows_posix_unsupported_concurrent_reader_observes_whole_files() {
    for code in [
        ERROR_NOT_SUPPORTED,
        ERROR_INVALID_PARAMETER,
        ERROR_INVALID_FUNCTION,
    ] {
        concurrent_reader_observes_whole_files(Fault::Rename(code), Method::MoveFile);
    }
}

fn open_legacy_concurrent_reader(
    path: &Path,
    retries_by_code: &mut std::collections::BTreeMap<u32, usize>,
) -> io::Result<File> {
    // Legacy Windows replacement does not promise that a racing open succeeds.
    // An open during delete-pending can report access denied even with delete
    // sharing, and a sharing violation is also possible on this path.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let result = File::open(path);
        let Some(code) = result.as_ref().err().and_then(io::Error::raw_os_error) else {
            return result;
        };
        let code = code as u32;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero()
            || !matches!(
                code,
                ERROR_ACCESS_DENIED | ERROR_DELETE_PENDING | ERROR_SHARING_VIOLATION
            )
        {
            return result;
        }
        *retries_by_code.entry(code).or_default() += 1;
        std::thread::sleep(Duration::from_millis(1).min(remaining));
    }
}

#[derive(Default)]
struct NameGapStreaks {
    started_at: Option<Instant>,
    count: usize,
    longest_closed: Duration,
}

impl NameGapStreaks {
    fn record_failed_open(&mut self, now: Instant, error: &io::Error) -> bool {
        // Match the product's retryable open errors for a previously seen file.
        // Observe the first failure directly instead of hiding it behind retries.
        if !matches!(
            error.raw_os_error().map(|code| code as u32),
            Some(ERROR_FILE_NOT_FOUND | ERROR_ACCESS_DENIED | ERROR_DELETE_PENDING)
        ) {
            return false;
        }
        if self.started_at.is_none() {
            self.started_at = Some(now);
            self.count += 1;
        }
        true
    }

    fn record_whole_read(&mut self, now: Instant) {
        if let Some(started_at) = self.started_at.take() {
            self.longest_closed = self.longest_closed.max(now - started_at);
        }
    }

    fn can_wait_for_recovery(&self, now: Instant) -> bool {
        self.started_at
            .is_some_and(|started_at| now - started_at < POSIX_NAME_GAP_LIMIT)
    }

    fn longest_observed(&self, now: Instant) -> Duration {
        self.longest_closed
            .max(self.started_at.map_or(Duration::ZERO, |start| now - start))
    }

    fn all_recovered_within_limit(&self) -> bool {
        self.started_at.is_none() && self.longest_closed <= POSIX_NAME_GAP_LIMIT
    }
}

#[test]
fn windows_posix_concurrent_reader_tracks_name_gap_streaks() {
    let denied = io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32);
    let missing = io::Error::from_raw_os_error(ERROR_FILE_NOT_FOUND as i32);
    let pending = io::Error::from_raw_os_error(ERROR_DELETE_PENDING as i32);
    let sharing = io::Error::from_raw_os_error(ERROR_SHARING_VIOLATION as i32);
    let start = Instant::now();
    let mut streaks = NameGapStreaks::default();
    streaks.record_whole_read(start);
    assert!(!streaks.record_failed_open(start, &sharing));
    assert_eq!(streaks.count, 0);

    assert!(streaks.record_failed_open(start, &denied));
    let second_miss = start + Duration::from_millis(750);
    assert!(streaks.record_failed_open(second_miss, &missing));
    assert_eq!(streaks.count, 1);
    assert_eq!(
        streaks.longest_observed(second_miss),
        Duration::from_millis(750)
    );
    assert!(!streaks.all_recovered_within_limit());
    assert!(streaks.can_wait_for_recovery(second_miss));
    assert!(!streaks.can_wait_for_recovery(start + Duration::from_secs(1)));

    streaks.record_whole_read(start + Duration::from_secs(1));
    assert!(streaks.all_recovered_within_limit());
    assert!(!streaks.can_wait_for_recovery(start + Duration::from_secs(1)));

    let start = start + Duration::from_secs(2);
    assert!(streaks.record_failed_open(start, &pending));
    streaks.record_whole_read(start + Duration::from_micros(1_000_001));
    assert!(streaks.record_failed_open(start + Duration::from_secs(2), &missing));
    let end = start + Duration::from_millis(2_050);
    streaks.record_whole_read(end);
    assert_eq!(streaks.count, 3);
    assert_eq!(
        streaks.longest_observed(end),
        Duration::from_micros(1_000_001)
    );
    assert!(!streaks.all_recovered_within_limit());
}

#[test]
fn windows_posix_concurrent_reader_counts_a_delete_pending_name_as_a_gap() {
    use windows_sys::Win32::Storage::FileSystem::{FileDispositionInfo, FILE_DISPOSITION_INFO};

    let (_dir, path) = fixture();
    let handle = OpenOptions::new().access_mode(DELETE).open(&path).unwrap();
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // Legacy disposition leaves the name delete-pending while the handle is held.
    // SAFETY: the live handle has delete access and the buffer matches the info class.
    let ok = unsafe {
        SetFileInformationByHandle(
            handle.as_raw_handle(),
            FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of_val(&disposition) as u32,
        )
    };
    assert_ne!(ok, 0, "{}", io::Error::last_os_error());
    let error = File::open(&path).unwrap_err();
    assert!(
        matches!(
            error.raw_os_error().map(|code| code as u32),
            Some(ERROR_ACCESS_DENIED | ERROR_DELETE_PENDING)
        ),
        "expected a delete-pending open refusal, got {error}"
    );
    let mut streaks = NameGapStreaks::default();
    assert!(streaks.record_failed_open(Instant::now(), &error));
    assert_eq!(streaks.count, 1);
    assert!(!streaks.all_recovered_within_limit());
}

fn concurrent_reader_observes_whole_files(
    fault: Fault,
    method: Method,
) -> (usize, usize, NameGapStreaks) {
    use std::io::Read;
    use std::sync::mpsc::{channel, sync_channel};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.txt");
    eprintln!(
        "concurrent-reader fixture={} fault={fault:?}",
        path.display()
    );
    let old = vec![b'x'; 64 * 1024];
    let new = vec![b'y'; 64 * 1024];
    std::fs::write(&path, &old).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(Barrier::new(2));
    let (pause_reader, pause_requests) = sync_channel(0);
    let (resume_reader, resume_requests) = channel();
    let reader = {
        let path = path.clone();
        let stop = stop.clone();
        let ready = ready.clone();
        let (old, new) = (old.clone(), new.clone());
        std::thread::spawn(move || {
            let mut missing = 0;
            let mut streaks = NameGapStreaks::default();
            let mut missing_codes = std::collections::BTreeMap::new();
            let mut retries_by_code = std::collections::BTreeMap::new();
            let mut reads = 0;
            ready.wait();
            // If the writer finishes during a POSIX name gap, give the reader
            // the rest of the same one-second window to observe recovery.
            while !stop.load(Ordering::Acquire)
                || method == Method::PosixRename && streaks.can_wait_for_recovery(Instant::now())
            {
                let opened = if method == Method::MoveFile {
                    open_legacy_concurrent_reader(&path, &mut retries_by_code)
                } else {
                    File::open(&path)
                };
                let result = opened
                    .map_err(|error| ("open", error))
                    .and_then(|mut file| {
                        let mut content = Vec::with_capacity(old.len());
                        file.read_to_end(&mut content)
                            .map_err(|error| ("read", error))?;
                        Ok(content)
                    });
                match result {
                    Ok(content) => {
                        assert!(
                            content == old || content == new,
                            "reader observed partial or torn contents ({} bytes)",
                            content.len()
                        );
                        if streaks.started_at.is_some() {
                            streaks.record_whole_read(Instant::now());
                        }
                    }
                    Err((stage, error)) => {
                        let missed = if method == Method::PosixRename {
                            stage == "open" && streaks.record_failed_open(Instant::now(), &error)
                        } else {
                            error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32)
                        };
                        assert!(missed, "reader {stage}: {error}");
                        missing += 1;
                        *missing_codes
                            .entry((stage, error.raw_os_error()))
                            .or_insert(0usize) += 1;
                    }
                }
                reads += 1;
                // Accept the pause only after closing the read handle. Stay
                // paused until replacement finishes or the writer shuts down.
                if method == Method::MoveFile
                    && pause_requests.try_recv().is_ok()
                    && resume_requests.recv().is_err()
                {
                    break;
                }
            }
            let longest_streak_us = streaks.longest_observed(Instant::now()).as_micros();
            (
                reads,
                missing,
                missing_codes,
                retries_by_code,
                streaks,
                longest_streak_us,
            )
        })
    };
    ready.wait();
    let writes = std::panic::catch_unwind(|| {
        for iteration in 0..200 {
            let bytes = if iteration % 2 == 0 { &old } else { &new };
            // Early in-place exits do not call the Windows replacement policy.
            // Clear the previous result so those writes cannot reuse its method.
            LAST_METHOD.set(None);
            LAST_REASON.with(|reason| reason.borrow_mut().clear());
            if method == Method::MoveFile {
                let pause_reader = pause_reader.clone();
                BEFORE_MOVE_FILE.set(Some(Box::new(move || {
                    // This send cannot complete while the reader holds the file.
                    // A disconnected reader's panic is reported when joined.
                    let _ = pause_reader.send(());
                })));
            }
            let result = with_fault(fault, || atomic_write_source(&path, bytes));
            LAST_REASON.with(|reason| {
                let reason = reason.borrow();
                result.unwrap_or_else(|error| panic!("writer: {error}; {reason}"));
                assert_eq!(LAST_METHOD.get(), Some(method), "{reason}");
            });
            if method == Method::MoveFile {
                assert!(BEFORE_MOVE_FILE.take().is_none(), "reader was not paused");
                if resume_reader.send(()).is_err() {
                    break;
                }
            }
        }
    });
    BEFORE_MOVE_FILE.set(None);
    stop.store(true, Ordering::Release);
    drop(resume_reader);
    let read_result = reader.join();
    if let Err(panic) = writes {
        std::panic::resume_unwind(panic);
    }
    let (reads, missing, missing_codes, retries_by_code, streaks, longest_streak_us) =
        read_result.unwrap();
    LAST_REASON.with(|reason| {
        eprintln!(
            "concurrent-reader reads={reads} missing={missing} name_gap_streaks={} longest_name_gap_streak_us={longest_streak_us} name_gap_streak_open={} missing_by_stage_and_os_code={missing_codes:?} open_retries_by_os_code={retries_by_code:?} last_writer_reason={}",
            streaks.count,
            streaks.started_at.is_some(),
            reason.borrow(),
        );
    });
    assert!(reads > missing, "reader never observed a complete file");
    assert_eq!(std::fs::read(&path).unwrap(), new);
    assert_no_temporary(dir.path());
    (reads, missing, streaks)
}

/// Run on native Windows: cargo test -p agent-file-tools --lib --
/// windows_posix_1000_edit_benchmark --ignored --nocapture
#[test]
#[ignore = "1,000 durable 2 MiB edits per replacement method"]
fn windows_posix_1000_edit_benchmark() {
    for (method, fault) in [
        (Method::MoveFile, Fault::Rename(ERROR_NOT_SUPPORTED)),
        (Method::PosixRename, Fault::None),
    ] {
        let (dir, path) = fixture();
        let bytes = vec![b'x'; 2 * 1024 * 1024];
        std::fs::write(&path, &bytes).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(Barrier::new(2));
        let reader = {
            let (path, stop, ready) = (path.clone(), stop.clone(), ready.clone());
            std::thread::spawn(move || {
                let (mut reads, mut missing, mut sharing) = (0, 0, 0);
                ready.wait();
                while !stop.load(Ordering::Acquire) {
                    match std::fs::read(&path) {
                        Ok(content) => assert_eq!(content.len(), 2 * 1024 * 1024),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => missing += 1,
                        Err(error) if error.raw_os_error() == Some(32) => sharing += 1,
                        Err(error) => panic!("reader: {error}"),
                    }
                    reads += 1;
                }
                (reads, missing, sharing)
            })
        };
        ready.wait();
        let started = std::time::Instant::now();
        let mut errors = 0;
        let mut in_place = 0;
        FALLBACK_COUNTS.with(|counts| counts.borrow_mut().clear());
        with_fault(fault, || {
            for _ in 0..1000 {
                if atomic_write_source(&path, &bytes).is_err() {
                    errors += 1;
                }
                if LAST_METHOD.get() == Some(Method::InPlace) {
                    in_place += 1;
                }
            }
        });
        stop.store(true, Ordering::Release);
        let (reads, missing, sharing) = reader.join().unwrap();
        println!("{method:?}: edits=1000 bytes={} elapsed_ms={} reads={reads} not_found={missing} sharing_violations={sharing} write_errors={errors} in_place={in_place}", bytes.len(), started.elapsed().as_millis());
        FALLBACK_COUNTS.with(|counts| {
            let counts = counts.borrow();
            let count = |reason: &str| counts.get(reason).copied().unwrap_or(0);
            let unsupported: usize = counts.iter().filter(|(reason, _)| reason.starts_with("rename unsupported:")).map(|(_, count)| count).sum();
            println!("{method:?}: fallback_attributes_differ={} fallback_owner_sid_differs={} fallback_path_unrepresentable={} fallback_unsupported_filesystem={unsupported} fallback_reasons={counts:?}", count("file attributes differ"), count("owner SIDs differ"), count("rename namespace is unsupported"));
        });
        if method == Method::PosixRename {
            assert_eq!(LAST_METHOD.get(), Some(method));
            assert!(reads > 0);
            assert_eq!((missing, sharing, errors, in_place), (0, 0, 0, 0));
        }
        assert_no_temporary(dir.path());
    }
}
