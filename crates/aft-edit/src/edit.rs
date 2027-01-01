//! Shared edit engine: byte-offset conversion, content replacement,
//! syntax validation, and auto-backup orchestration.
//!
//! Used by `write`, `edit_symbol`, `edit_match`, and `batch` commands.

#![cfg_attr(test, allow(clippy::items_after_test_module))]

use std::borrow::Cow;

pub(crate) type FileReporter =
    fn(&str, Option<&str>, Option<&str>, Option<&str>, &'static str, Option<(&str, Option<&str>)>);

static FILE_REPORTER: std::sync::OnceLock<FileReporter> = std::sync::OnceLock::new();

#[doc(hidden)]
pub fn register_file_reporter(reporter: FileReporter) {
    let _ = FILE_REPORTER.set(reporter);
}

#[cfg(any(test, feature = "test-support"))]
pub fn file_reporter_registered() -> bool {
    FILE_REPORTER.get().is_some()
}

#[doc(hidden)]
pub fn report_file(
    file: &str,
    old_path: Option<&str>,
    before: Option<&str>,
    after: Option<&str>,
    change: &'static str,
) {
    report_file_with_input_paths(file, old_path, before, after, change, None);
}

use std::path::Path;

#[cfg(windows)]
#[doc(hidden)]
pub mod delete_tree_win;

#[doc(hidden)]
pub mod case_rename;
#[doc(hidden)]
pub mod remote_links;

use crate::config::Config;

use crate::error::AftError;

use crate::format;

use crate::parser::{
    detect_language, detect_language_any, dynamic_language_for_extension,
    parse_source_with_cached_parser, FileParser, LangId,
};

use guarded::ReplaceError;
use ports::{BackupSnapshots, SnapshotRequest};

mod c_preprocessor;
mod checker_rewrites;
#[doc(hidden)]
pub mod display_diff;

#[doc(hidden)]
pub mod ports;

#[cfg(test)]
pub(crate) mod test_launcher;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support;

mod moved_access;

#[doc(hidden)]
pub mod guarded;
#[doc(hidden)]
pub mod text_target;

#[cfg(windows)]
#[doc(hidden)]
pub mod finished_file;
#[cfg(windows)]
mod windows_replace;

use aft_base::held_entry::HeldEntry;
use aft_base::{settings_approval, settings_notes};

/// How [`atomic_write_source`] stored the new bytes.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceWriteMode {
    /// A synced sibling file replaced the target by rename, or created it.
    Replaced,
    /// The existing file was rewritten and synced in place, because a
    /// replacement file could not be created or could not keep its hard links,
    /// owner, group, mode, ACLs or extended attributes exactly.
    InPlace,
}

/// What [`atomic_write_source`] did, plus warnings the caller must show.

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct SourceWriteOutcome {
    pub(crate) mode: SourceWriteMode,
    /// Each warning starts with a stable code and a colon:
    /// `recovery_copy_found`, `no_recovery_copy`, `mode_not_restored`,
    /// `access_not_kept` or `non_atomic_windows_write`.
    pub warnings: Vec<String>,
}

/// Write a source file so that a failed write leaves the original bytes
/// untouched whenever that is possible without changing who can read or reach
/// the file.
///
/// Replacing a file gives the path a new file, which keeps nothing of the old
/// one's links, owner, group, ACLs or extended attributes unless they are
/// copied. A replacement is used only when it matches the original:
/// - on Linux and macOS, a regular file with a single link, owned by the
///   current user, whose owner, group, mode, extended attributes and ACL
///   were copied onto the replacement and read back equal (on Linux the ACL
///   is an extended attribute; on macOS it is copied by `fcopyfile` and read
///   back with `acl_get_fd_np`);
/// - on Windows, a single-link file replaced by POSIX or MoveFileExW rename
///   only when its owner, streams and metadata permit it. The
///   temporary gets the file's own protected DACL before any content is
///   written, so it is never readable by more users than the file. Named
///   streams are copied and synced before rename; Windows regenerates short names.
///
/// Any other existing file is rewritten in place, as editors do when a
/// backup-and-rename would alter the file, so access is never silently
/// widened. An in-place write first saves the original bytes to a private
/// recovery copy next to the file and restores them if the write fails; a
/// crash mid-write leaves that copy behind, and the next write to the file
/// reports it. Every source write path, including syntax rollback and
/// hashline transactions, goes through this one decision.

#[doc(hidden)]
pub fn atomic_write_source(path: &Path, bytes: &[u8]) -> std::io::Result<SourceWriteOutcome> {
    atomic_write_source_with_mode(path, bytes, None)
}

/// Like [`atomic_write_source`], for a file that was just renamed to `path`.
/// The call's check looked `path` up before that. When only the case of the
/// name changes, Windows found the old name then, and a write to the place that
/// the check noted would bring it back.
pub(crate) fn atomic_write_renamed(
    path: &Path,
    bytes: &[u8],
    original: &[u8],
) -> std::io::Result<SourceWriteOutcome> {
    let entry = aft_base::held_entry::HeldEntry::of(path)?;
    // The rename changes the file's metadata, not the bytes the update used.
    let seen = mutation::Version::existing(path, original.into());
    atomic_write_source_to(
        path,
        bytes,
        None,
        SourceWriteTarget::RestoreIf {
            entry: &entry,
            create_only: false,
            check: &|| {
                guarded::last_look(path, || seen.check_exact_bytes(path))
                    .map_err(std::io::Error::other)
            },
        },
        |file, bytes| {
            use std::io::Write;
            file.write_all(bytes)
        },
    )
}

/// Create `path` for a file being moved from `moved_from`, keeping its mode,
/// extended attributes and ACL (see [`moved_access`]). Fails when something
/// already exists at `path`. The caller deletes `moved_from`.
pub(crate) fn atomic_create_source(
    path: &Path,
    bytes: &[u8],
    moved_from: &Path,
) -> std::io::Result<SourceWriteOutcome> {
    atomic_write_source_to(
        path,
        bytes,
        None,
        SourceWriteTarget::CreateNew { moved_from },
        |file, bytes| {
            use std::io::Write;
            file.write_all(bytes)
        },
    )
}

/// [`atomic_write_source`] without its slow-write log line, so the
/// `edit_latency_probe` example can read the write's split from
/// [`crate::backup::latency::take`] afterwards. Not for production callers.

#[doc(hidden)]
pub fn write_source_for_probe(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    atomic_write_source_with(path, bytes, None, |file, bytes| {
        use std::io::Write;
        file.write_all(bytes)
    })
    .map(|_| ())
}

fn atomic_write_source_with(
    path: &Path,
    bytes: &[u8],
    restore_mode: Option<u32>,
    writer: impl FnMut(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<SourceWriteOutcome> {
    atomic_write_source_to(
        path,
        bytes,
        restore_mode,
        SourceWriteTarget::ReplaceOrCreate,
        writer,
    )
}

#[derive(Clone, Copy)]
enum SourceWriteTarget<'a> {
    ReplaceOrCreate,
    /// Replace the file only if this check passes. It runs as the last thing
    /// before the new content takes effect.
    ReplaceIf(&'a dyn Fn() -> std::io::Result<()>),
    RestoreIf {
        entry: &'a aft_base::held_entry::HeldEntry,
        create_only: bool,
        check: &'a dyn Fn() -> std::io::Result<()>,
    },
    CreateNew {
        moved_from: &'a Path,
    },
}

/// Write `bytes`, and note them for the path's undo step, and the change if
/// `path` is a CortexKit settings file. A write that fails gives no note: the
/// old content is still there or back, or nobody can tell what the file holds.
fn atomic_write_source_to(
    path: &Path,
    bytes: &[u8],
    restore_mode: Option<u32>,
    target: SourceWriteTarget<'_>,
    writer: impl FnMut(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<SourceWriteOutcome> {
    let watched = settings_notes::watch(path);
    let written = replace_or_rewrite(path, bytes, restore_mode, target, writer)?;
    crate::backup::installed::wrote(path, bytes);
    if let Some(watched) = watched {
        watched.wrote(bytes);
    }
    Ok(written)
}

fn replace_or_rewrite(
    path: &Path,
    bytes: &[u8],
    mut restore_mode: Option<u32>,
    target: SourceWriteTarget<'_>,
    mut writer: impl FnMut(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<SourceWriteOutcome> {
    use crate::durability::{sync_immediately, EventKind};
    use std::fs;
    use std::io;
    let still_expected: &dyn Fn() -> io::Result<()> = match target {
        SourceWriteTarget::ReplaceIf(still_expected)
        | SourceWriteTarget::RestoreIf {
            check: still_expected,
            ..
        } => still_expected,
        _ => &expects_nothing,
    };
    let moved_from = match target {
        SourceWriteTarget::CreateNew { moved_from } => Some(moved_from),
        _ => None,
    };
    let create_only = moved_from.is_some()
        || matches!(
            target,
            SourceWriteTarget::RestoreIf {
                create_only: true,
                ..
            }
        );
    // The folder stays open from here on, and every step below works in it, so
    // the write lands in the place that was checked or fails. A link that the
    // check followed is written through, as an in-place write would, rather
    // than replaced with a regular file.
    let destination = match target {
        SourceWriteTarget::RestoreIf { entry, .. } => entry.clone(),
        _ if create_only => HeldEntry::of(path)?,
        _ => HeldEntry::for_content(path)?,
    };
    // Preserve the existing file's write-access checks even when its parent
    // directory would permit replacing a read-only file by rename.
    let original = match destination.kind()? {
        // Never open a competing create as an existing file for an in-place write.
        Some(_) if create_only => return Err(io::ErrorKind::AlreadyExists.into()),
        Some(_) => {
            let file = destination.open(false, true)?;
            remote_links::check_open(&file, destination.shown())?;
            Some(file.metadata()?)
        }
        None => None,
    };
    let mut warnings = Vec::new();
    if let Some(metadata) = original.as_ref() {
        warnings.extend(source_recovery::leftover_copy_warnings(&destination));
        if !source_replacement::may_keep_access(&destination, metadata) {
            return write_source_in_place(
                &destination,
                metadata,
                bytes,
                &mut writer,
                warnings,
                restore_mode,
                still_expected,
            );
        }
    }
    let write_temp = crate::backup::latency::time(crate::backup::latency::Part::WriteTemp);
    let temporary = destination.sibling(format!(".aft-source-{}.tmp", random_suffix()?));
    let moved_from = moved_from.map(HeldEntry::for_content).transpose()?;
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        // Restrict the file from the start: someone who opened it while it was
        // still empty could read a private file's content later.
        match (&moved_from, &original) {
            (Some(source), _) => Some(moved_access::mode(&moved_access::open(source)?)?),
            (None, Some(metadata)) => Some(metadata.permissions().mode() & 0o777),
            (None, None) => None,
        }
    };
    #[cfg(not(unix))]
    let mode = None;
    let file = match temporary.create_new(mode) {
        Ok(file) => file,
        // A writable file in a directory that refuses new entries can still be
        // rewritten in place, as it could before replacement writes existed.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let Some(metadata) = original.as_ref() else {
                return Err(error);
            };
            return write_source_in_place(
                &destination,
                metadata,
                bytes,
                &mut writer,
                warnings,
                restore_mode,
                still_expected,
            );
        }
        Err(error) => return Err(error),
    };
    struct RemoveTemporary {
        entry: HeldEntry,
        file: Option<fs::File>,
    }
    impl Drop for RemoveTemporary {
        fn drop(&mut self) {
            self.file.take();
            let _ = self.entry.remove_file();
        }
    }
    let mut cleanup = RemoveTemporary {
        entry: temporary.clone(),
        file: Some(file),
    };
    let file = cleanup.file.as_mut().expect("temporary file is open");
    if let Some(metadata) = original.as_ref() {
        // Copy and verify access metadata before any content is written, so a
        // replacement that cannot match the original costs nothing to abandon.
        if !source_replacement::copy_access(&destination, &temporary, file, metadata) {
            drop(cleanup);
            return write_source_in_place(
                &destination,
                metadata,
                bytes,
                &mut writer,
                warnings,
                restore_mode,
                still_expected,
            );
        }
    }
    remote_links::check_open(file, temporary.shown())?;
    if let Some(source) = &moved_from {
        restore_mode = moved_access::copy(source, &destination, &temporary, file, &mut warnings)?;
    }
    #[cfg(unix)]
    if let Some(mode) = restore_mode {
        use std::os::unix::fs::PermissionsExt;
        // Start with only the permission bits allowed by both modes, so a
        // more restrictive saved mode also protects the bytes while writing.
        let current = file.metadata()?.permissions().mode();
        if current & 0o777 & !mode != 0 {
            set_source_mode(file, current & mode & 0o7777)?;
        }
    }
    writer(file, bytes)?;
    // Writing can clear set-id bits; set the mode before syncing.
    match (restore_mode, original.as_ref()) {
        #[cfg(unix)]
        (Some(mode), _) => set_source_mode(file, mode)?,
        (_, Some(metadata)) => file.set_permissions(metadata.permissions())?,
        _ => {}
    }
    drop(write_temp);
    let write_sync = crate::backup::latency::time(crate::backup::latency::Part::WriteSync);
    sync_immediately(file, temporary.shown(), EventKind::FileSync)
        .map_err(|error| io::Error::new(error.kind(), format!("durability: {error}")))?;
    drop(write_sync);
    cleanup.file.take();
    if !create_only {
        remote_links::check_entry(&destination)?;
    }
    // Last, so that as little as possible happens between these checks and the
    // rename that puts the new content in place. The first can wait for an
    // answer, and the file can change meanwhile.
    settings_approval::before_write(path)?;
    still_expected()?;
    #[cfg(windows)]
    if let Some(metadata) = original.as_ref() {
        if source_replacement::replace_keeping_identity(&destination, &temporary)? {
            return Ok(SourceWriteOutcome {
                mode: SourceWriteMode::Replaced,
                warnings,
            });
        }
        drop(cleanup);
        warnings.push("non_atomic_windows_write: atomic replacement is unavailable for this file; saved in place without removing its name. Concurrent readers may see incomplete contents.".to_owned());
        return write_source_in_place(
            &destination,
            metadata,
            bytes,
            &mut writer,
            warnings,
            restore_mode,
            still_expected,
        );
    }
    {
        let _rename = crate::backup::latency::time(crate::backup::latency::Part::WriteRename);
        if create_only {
            // The temporary guard retries removal if hard-link publication
            // succeeded without removing the temporary name.
            let _ = temporary.publish_new(&destination)?;
        } else {
            temporary.rename_over(&destination)?;
        }
    }
    // The replacement has already committed; a directory sync failure cannot
    // be reported as a failed edit without implying the original still exists.
    let _dir_sync = crate::backup::latency::time(crate::backup::latency::Part::WriteDirSync);
    destination.sync_folder();
    Ok(SourceWriteOutcome {
        mode: SourceWriteMode::Replaced,
        warnings,
    })
}

fn expects_nothing() -> std::io::Result<()> {
    Ok(())
}

/// 32 random hex digits for sibling temporary and recovery file names.

fn random_suffix() -> std::io::Result<String> {
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(std::io::Error::other)?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Rewrite an existing file through its own inode, keeping every link, owner,
/// ACL and extended attribute.
///
/// Before the file is truncated its bytes are saved to a private recovery
/// copy (see [`source_recovery`]). If writing or syncing the new bytes fails,
/// the original bytes are written back in place and the copy is removed; if
/// that also fails, the error names the copy. On Unix a write by a non-owner
/// clears set-user-ID and set-group-ID bits, so the original mode is put back
/// and a `mode_not_restored` warning reports when that is refused.
///
/// Nothing is written if `still_expected`, the last check before the file is
/// truncated, fails.

fn write_source_in_place(
    destination: &HeldEntry,
    original: &std::fs::Metadata,
    bytes: &[u8],
    writer: &mut impl FnMut(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
    mut warnings: Vec<String>,
    restore_mode: Option<u32>,
    still_expected: &dyn Fn() -> std::io::Result<()>,
) -> std::io::Result<SourceWriteOutcome> {
    use std::io::{self, Read, Seek, SeekFrom, Write};
    #[cfg(windows)]
    crate::slog_debug!("source_replace method=InPlace reason=replacement cannot preserve metadata");
    let (mut file, saved) = match destination.open(true, true) {
        Ok(mut file) => {
            remote_links::check_open(&file, destination.shown())?;
            let mut saved = Vec::new();
            file.read_to_end(&mut saved)?;
            (file, Some(saved))
        }
        // A write-only file cannot be read back for a recovery copy.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            (destination.open(false, true)?, None)
        }
        Err(error) => return Err(error),
    };
    let shown = destination.shown();
    if saved.is_none() {
        remote_links::check_open(&file, shown)?;
    }
    let copy = match saved.as_deref() {
        Some(saved) => match source_recovery::save(destination, saved) {
            Ok(copy) => Some(copy),
            Err(error) => {
                warnings.push(format!(
                    "no_recovery_copy: {} was rewritten in place without a recovery copy ({error}); a crash during the write could have left it partly written",
                    shown.display()
                ));
                None
            }
        },
        None => {
            warnings.push(format!(
                "no_recovery_copy: {} is not readable, so it was rewritten in place without a recovery copy; a crash during the write could have left it partly written",
                shown.display()
            ));
            None
        }
    };
    if let Err(error) = settings_approval::before_write(shown).and_then(|()| still_expected()) {
        // The file is untouched, so the copy has nothing to recover.
        if let Some(copy) = &copy {
            source_recovery::discard(copy);
        }
        return Err(error);
    }
    fn rewrite(
        file: &mut std::fs::File,
        destination: &Path,
        content: &[u8],
        writer: &mut dyn FnMut(&mut std::fs::File, &[u8]) -> io::Result<()>,
        restore_mode: Option<u32>,
    ) -> io::Result<()> {
        remote_links::check_open(file, destination)?;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        writer(file, content)?;
        #[cfg(unix)]
        if let Some(mode) = restore_mode {
            set_source_mode(file, mode)?;
        }
        #[cfg(not(unix))]
        let _ = restore_mode;
        aft_store::sync::sync_all(file, destination)
            .map_err(|error| io::Error::new(error.kind(), format!("durability: {error}")))
    }
    if let Err(error) = rewrite(&mut file, shown, bytes, writer, restore_mode) {
        let Some(saved) = saved.as_deref() else {
            return Err(error);
        };
        #[cfg(unix)]
        let rollback_mode = restore_mode.map(|_| {
            use std::os::unix::fs::PermissionsExt;
            original.permissions().mode()
        });
        #[cfg(not(unix))]
        let rollback_mode = None;
        let restored = rewrite(
            &mut file,
            shown,
            saved,
            &mut |file, content| file.write_all(content),
            rollback_mode,
        );
        return match (restored, copy) {
            (Ok(()), copy) => {
                if let Some(copy) = copy {
                    let _ = copy.remove_file();
                }
                Err(error)
            }
            (Err(restore_error), Some(copy)) => Err(io::Error::new(
                error.kind(),
                format!(
                    "{error}; restoring the original bytes of {} also failed ({restore_error}); they are saved in {}",
                    shown.display(),
                    copy.shown().display()
                ),
            )),
            (Err(restore_error), None) => Err(io::Error::new(
                error.kind(),
                format!(
                    "{error}; restoring the original bytes of {} also failed ({restore_error})",
                    shown.display()
                ),
            )),
        };
    }
    #[cfg(unix)]
    if restore_mode.is_none() {
        use std::os::unix::fs::PermissionsExt;
        let wanted = original.permissions().mode() & 0o7777;
        let now = file.metadata()?.permissions().mode() & 0o7777;
        #[cfg(any(test, feature = "test-support"))]
        let forced = FORCE_MODE_RESTORE_FAILURE.with(std::cell::Cell::get);
        #[cfg(not(any(test, feature = "test-support")))]
        let forced = false;
        if now != wanted || forced {
            // Read the mode back: some file systems accept the call but drop
            // set-id bits, which must not pass silently either.
            let restored = !forced
                && file.set_permissions(original.permissions()).is_ok()
                && file
                    .metadata()
                    .is_ok_and(|metadata| metadata.permissions().mode() & 0o7777 == wanted);
            if !restored {
                warnings.push(format!(
                    "mode_not_restored: writing {} changed its mode from {wanted:o} to {now:o} (the system clears set-user-ID and set-group-ID bits on write), and it could not be set back",
                    shown.display()
                ));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = original;
    if let Some(copy) = copy {
        source_recovery::discard(&copy);
    }
    Ok(SourceWriteOutcome {
        mode: SourceWriteMode::InPlace,
        warnings,
    })
}

/// Decides whether a replacement file can carry an existing file's access
/// metadata, and copies that metadata onto the replacement.

mod source_replacement {
    use std::fs::{File, Metadata};

    use aft_base::held_entry::HeldEntry;

    /// Cheap checks that rule out a replacement before a temporary exists: a
    /// rename would split a hard link, and only the owner can give a new file
    /// the original's owner.
    #[cfg(unix)]
    pub(super) fn may_keep_access(_destination: &HeldEntry, metadata: &Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        metadata.is_file() && metadata.nlink() == 1 && metadata.uid() == euid
    }

    /// A replacement changes only one name, so a file with more than one hard
    /// link must be written in place to retain its other names.
    #[cfg(windows)]
    pub(super) fn may_keep_access(destination: &HeldEntry, metadata: &Metadata) -> bool {
        metadata.is_file() && super::windows_replace::link_count(&destination.location()) == Some(1)
    }

    /// Other platforms offer no checked way to copy ACLs, so a replacement
    /// could widen access; their existing files are rewritten in place.
    #[cfg(not(any(unix, windows)))]
    pub(super) fn may_keep_access(_destination: &HeldEntry, _metadata: &Metadata) -> bool {
        false
    }

    /// Give `replacement` the original's group, mode and extended attributes,
    /// then read them back. Returns false when any of them cannot be matched.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn copy_access(
        destination: &HeldEntry,
        _replacement_entry: &HeldEntry,
        replacement: &File,
        original: &Metadata,
    ) -> bool {
        use std::os::unix::fs::MetadataExt;
        let Ok(source) = destination.open(true, false) else {
            return false;
        };
        // The original may have changed since it was first inspected; decide
        // on the open handle so the copied metadata belongs to one file.
        let Ok(current) = source.metadata() else {
            return false;
        };
        if current.dev() != original.dev() || current.ino() != original.ino() {
            return false;
        }
        let Ok(created) = replacement.metadata() else {
            return false;
        };
        if created.gid() != original.gid()
            && std::os::unix::fs::fchown(replacement, None, Some(original.gid())).is_err()
        {
            return false;
        }
        if replacement.set_permissions(original.permissions()).is_err() {
            return false;
        }
        let Ok(wanted) = xattrs::snapshot(&source) else {
            return false;
        };
        if xattrs::copy_platform_security(&source, replacement).is_err()
            || xattrs::replace_all(replacement, &wanted).is_err()
        {
            return false;
        }
        #[cfg(target_os = "macos")]
        let Some(birth) = copy_creation_date(&current, replacement) else {
            // Rewriting the original keeps its creation date when this volume
            // cannot preserve it on a replacement.
            return false;
        };
        let Ok(copied) = replacement.metadata() else {
            return false;
        };
        #[cfg(target_os = "macos")]
        if copied.created().ok() != Some(birth) {
            return false;
        }
        copied.uid() == original.uid()
            && copied.gid() == original.gid()
            && copied.mode() == original.mode()
            && xattrs::snapshot(replacement).is_ok_and(|actual| actual == wanted)
            && xattrs::platform_acls_match(&source, replacement)
    }

    #[cfg(target_os = "macos")]
    fn copy_creation_date(
        original: &Metadata,
        replacement: &File,
    ) -> Option<std::time::SystemTime> {
        use std::os::darwin::fs::FileTimesExt;
        let birth = original.created().ok()?;
        replacement
            .set_times(std::fs::FileTimes::new().set_created(birth))
            .ok()?;
        Some(birth)
    }

    /// Give the temporary the file's own protected DACL before any content is
    /// written. The folder's inherited ACL can admit users the file does not.
    #[cfg(windows)]
    pub(super) fn copy_access(
        destination: &HeldEntry,
        replacement: &HeldEntry,
        _replacement: &File,
        _original: &Metadata,
    ) -> bool {
        super::windows_dacl::copy_protected(&destination.location(), &replacement.location())
            .is_ok()
    }

    /// Other systems offer no checked way to copy ACLs, so a replacement
    /// could widen access; their existing files are rewritten in place.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub(super) fn copy_access(
        _destination: &HeldEntry,
        _replacement_entry: &HeldEntry,
        _replacement: &File,
        _original: &Metadata,
    ) -> bool {
        false
    }

    /// Replace `destination` with the synced `replacement` through a guarded
    /// POSIX or MoveFileExW rename. Returns `Ok(false)` without removing
    /// the original name when neither is safe, so the caller can report the
    /// loss of atomicity and rewrite the file in place instead.
    #[cfg(windows)]
    pub(super) fn replace_keeping_identity(
        destination: &HeldEntry,
        replacement: &HeldEntry,
    ) -> std::io::Result<bool> {
        super::windows_replace::replace(&destination.location(), &replacement.location())
    }

    /// Extended attributes read and written through open file descriptors.
    /// On Linux this includes `system.posix_acl_access`, the stored POSIX ACL.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) mod xattrs {
        use std::collections::BTreeMap;
        use std::ffi::{CStr, CString};
        use std::fs::File;
        use std::io;
        use std::os::fd::AsRawFd;

        pub(crate) type Snapshot = BTreeMap<CString, Vec<u8>>;

        /// Sizes can grow between the length query and the read; retry a few
        /// times rather than looping forever on a file that keeps changing.
        const SIZE_RETRIES: usize = 8;

        fn unsupported(error: &io::Error) -> bool {
            error.raw_os_error() == Some(libc::ENOTSUP)
                || error.raw_os_error() == Some(libc::EOPNOTSUPP)
        }

        #[cfg(target_os = "linux")]
        unsafe fn list_raw(fd: i32, buffer: *mut libc::c_char, size: usize) -> isize {
            libc::flistxattr(fd, buffer, size)
        }
        #[cfg(target_os = "macos")]
        unsafe fn list_raw(fd: i32, buffer: *mut libc::c_char, size: usize) -> isize {
            libc::flistxattr(fd, buffer, size, 0)
        }
        #[cfg(target_os = "linux")]
        unsafe fn get_raw(fd: i32, name: &CStr, value: *mut libc::c_void, size: usize) -> isize {
            libc::fgetxattr(fd, name.as_ptr(), value, size)
        }
        #[cfg(target_os = "macos")]
        unsafe fn get_raw(fd: i32, name: &CStr, value: *mut libc::c_void, size: usize) -> isize {
            libc::fgetxattr(fd, name.as_ptr(), value, size, 0, 0)
        }
        #[cfg(target_os = "linux")]
        unsafe fn set_raw(fd: i32, name: &CStr, value: &[u8]) -> i32 {
            libc::fsetxattr(fd, name.as_ptr(), value.as_ptr().cast(), value.len(), 0)
        }
        #[cfg(target_os = "macos")]
        unsafe fn set_raw(fd: i32, name: &CStr, value: &[u8]) -> i32 {
            libc::fsetxattr(fd, name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0)
        }
        #[cfg(target_os = "linux")]
        unsafe fn remove_raw(fd: i32, name: &CStr) -> i32 {
            libc::fremovexattr(fd, name.as_ptr())
        }
        #[cfg(target_os = "macos")]
        unsafe fn remove_raw(fd: i32, name: &CStr) -> i32 {
            libc::fremovexattr(fd, name.as_ptr(), 0)
        }

        /// Read a variable-length attribute buffer with the usual
        /// query-size-then-read protocol.
        fn read_sized(mut read: impl FnMut(*mut u8, usize) -> isize) -> io::Result<Vec<u8>> {
            for _ in 0..SIZE_RETRIES {
                let size = read(std::ptr::null_mut(), 0);
                if size < 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut buffer = vec![0u8; size as usize];
                if buffer.is_empty() {
                    return Ok(buffer);
                }
                let read_size = read(buffer.as_mut_ptr(), buffer.len());
                if read_size >= 0 {
                    buffer.truncate(read_size as usize);
                    return Ok(buffer);
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ERANGE) {
                    return Err(error);
                }
            }
            Err(io::Error::other("extended attributes kept changing size"))
        }

        /// Every extended attribute visible to this process, by name. A file
        /// system without extended attributes has an empty snapshot.
        pub(crate) fn snapshot(file: &File) -> io::Result<Snapshot> {
            let fd = file.as_raw_fd();
            // SAFETY: the buffer pointer and size describe a live allocation
            // (or are null and zero for the size query).
            let names =
                match read_sized(|buffer, size| unsafe { list_raw(fd, buffer.cast(), size) }) {
                    Ok(names) => names,
                    Err(error) if unsupported(&error) => return Ok(Snapshot::new()),
                    Err(error) => return Err(error),
                };
            let mut snapshot = Snapshot::new();
            for name in names
                .split(|byte| *byte == 0)
                .filter(|name| !name.is_empty())
            {
                let name = CString::new(name).map_err(io::Error::other)?;
                // SAFETY: as above; `name` is a NUL-terminated C string.
                let value =
                    read_sized(|buffer, size| unsafe { get_raw(fd, &name, buffer.cast(), size) })?;
                snapshot.insert(name, value);
            }
            Ok(snapshot)
        }

        /// Make `file`'s extended attributes exactly `wanted`, removing any it
        /// received on creation (for example an ACL inherited from the parent
        /// directory's default ACL).
        pub(crate) fn replace_all(file: &File, wanted: &Snapshot) -> io::Result<()> {
            replace_except(file, wanted, |_| false)
        }

        /// [`replace_all`], leaving the attributes `skip` selects as they are.
        fn replace_except(
            file: &File,
            wanted: &Snapshot,
            skip: impl Fn(&CStr) -> bool,
        ) -> io::Result<()> {
            let fd = file.as_raw_fd();
            for name in snapshot(file)?
                .keys()
                .filter(|name| !wanted.contains_key(*name) && !skip(name.as_c_str()))
            {
                // SAFETY: `name` is a NUL-terminated C string.
                if unsafe { remove_raw(fd, name) } != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            for (name, value) in wanted.iter().filter(|(name, _)| !skip(name.as_c_str())) {
                // SAFETY: `name` is a NUL-terminated C string and `value` a
                // live byte slice.
                if unsafe { set_raw(fd, name, value) } != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        }

        /// Give `moved` the extended attributes and ACL of `source`, and none
        /// it inherited from its new folder. The kernel's own `security.*`
        /// attributes stay as they are: they hold labels it assigns itself,
        /// and file capabilities, which raise privileges like set-user-ID.
        #[cfg(target_os = "linux")]
        pub(crate) fn copy_to_moved(source: &File, moved: &File) -> io::Result<()> {
            replace_except(moved, &snapshot(source)?, |name| {
                name.to_bytes().starts_with(b"security.")
            })
        }

        /// Give `moved` the extended attributes and ACL of `source`, and no
        /// ACL entries it inherited from its new folder. The system's own
        /// copier decides which attributes a copy may carry.
        #[cfg(target_os = "macos")]
        pub(crate) fn copy_to_moved(source: &File, moved: &File) -> io::Result<()> {
            clear_extended_acl(moved)?;
            copy_platform_security(source, moved)?;
            if platform_acls_match(source, moved) {
                Ok(())
            } else {
                Err(io::Error::other("the copied ACL did not read back equal"))
            }
        }

        /// macOS ACLs are not extended attributes; copy them (and the
        /// attributes) with the system's own metadata copier.
        #[cfg(target_os = "macos")]
        pub(crate) fn copy_platform_security(source: &File, replacement: &File) -> io::Result<()> {
            // SAFETY: both descriptors are open for the duration of the call
            // and a null state is documented as allowed.
            let result = unsafe {
                libc::fcopyfile(
                    source.as_raw_fd(),
                    replacement.as_raw_fd(),
                    std::ptr::null_mut(),
                    libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
                )
            };
            if result == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }

        /// Linux stores POSIX ACLs as extended attributes, which
        /// [`replace_all`] already copies.
        #[cfg(target_os = "linux")]
        pub(crate) fn copy_platform_security(
            _source: &File,
            _replacement: &File,
        ) -> io::Result<()> {
            Ok(())
        }

        /// Linux ACLs, including an access ACL a new file inherits from its
        /// directory's default ACL, are the `system.posix_acl_access`
        /// attribute, so the attribute comparison already covers them.
        #[cfg(target_os = "linux")]
        pub(crate) fn platform_acls_match(_source: &File, _replacement: &File) -> bool {
            true
        }

        /// macOS ACLs are not extended attributes. A new file can inherit
        /// entries from its directory's inheritable ACEs, and `fcopyfile` is
        /// not relied on to remove them, so both ACLs are read back and must
        /// be equal (or both absent).
        #[cfg(target_os = "macos")]
        pub(crate) fn platform_acls_match(source: &File, replacement: &File) -> bool {
            match (extended_acl_text(source), extended_acl_text(replacement)) {
                (Ok(original), Ok(copied)) => original == copied,
                _ => false,
            }
        }

        #[cfg(target_os = "macos")]
        mod acl_sys {
            use std::ffi::{c_char, c_int, c_void};
            /// `ACL_TYPE_EXTENDED` from `<sys/acl.h>`.
            pub(super) const ACL_TYPE_EXTENDED: c_int = 0x0000_0100;
            extern "C" {
                pub(super) fn acl_get_fd_np(fd: c_int, acl_type: c_int) -> *mut c_void;
                pub(super) fn acl_to_text(acl: *mut c_void, len: *mut libc::ssize_t)
                    -> *mut c_char;
                pub(super) fn acl_free(object: *mut c_void) -> c_int;
                pub(super) fn acl_init(count: c_int) -> *mut c_void;
                pub(super) fn acl_set_fd_np(fd: c_int, acl: *mut c_void, acl_type: c_int) -> c_int;
            }
        }

        /// The file's extended ACL as text, or `None` when it has no ACL.
        #[cfg(target_os = "macos")]
        pub(crate) fn extended_acl_text(file: &File) -> io::Result<Option<String>> {
            // SAFETY: the descriptor is open for the duration of the call.
            let acl =
                unsafe { acl_sys::acl_get_fd_np(file.as_raw_fd(), acl_sys::ACL_TYPE_EXTENDED) };
            if acl.is_null() {
                let error = io::Error::last_os_error();
                return if error.raw_os_error() == Some(libc::ENOENT) {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
            // SAFETY: `acl` is a live ACL returned above; a null length
            // pointer is allowed.
            let text = unsafe { acl_sys::acl_to_text(acl, std::ptr::null_mut()) };
            let result = if text.is_null() {
                Err(io::Error::last_os_error())
            } else {
                // SAFETY: acl_to_text returns a NUL-terminated string.
                Ok(Some(
                    unsafe { CStr::from_ptr(text) }
                        .to_string_lossy()
                        .into_owned(),
                ))
            };
            // SAFETY: both objects were allocated by the ACL library and are
            // freed exactly once.
            unsafe {
                if !text.is_null() {
                    acl_sys::acl_free(text.cast());
                }
                acl_sys::acl_free(acl);
            }
            result
        }

        /// Remove every entry of the file's extended ACL, such as entries a new
        /// file inherited from its directory, and confirm none remain.
        #[cfg(target_os = "macos")]
        pub(crate) fn clear_extended_acl(file: &File) -> io::Result<()> {
            if extended_acl_text(file)?.is_none() {
                return Ok(());
            }
            // SAFETY: acl_init allocates an empty ACL or returns null.
            let empty = unsafe { acl_sys::acl_init(0) };
            if empty.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the descriptor is open and `empty` is a live ACL, freed
            // exactly once after the call.
            let set = unsafe {
                let set =
                    acl_sys::acl_set_fd_np(file.as_raw_fd(), empty, acl_sys::ACL_TYPE_EXTENDED);
                acl_sys::acl_free(empty);
                set
            };
            if set != 0 {
                return Err(io::Error::last_os_error());
            }
            match extended_acl_text(file)? {
                Some(text) if text.lines().skip(1).any(|line| !line.trim().is_empty()) => {
                    Err(io::Error::other("inherited ACL entries remain"))
                }
                _ => Ok(()),
            }
        }
    }
}

/// Copies a file's DACL onto a new sibling (a replacement temporary or a
/// recovery copy) before any content is written to it, so the sibling is
/// never readable by anyone the original file does not admit.

#[cfg(windows)]
mod windows_dacl {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Security::{
        GetFileSecurityW, GetSecurityDescriptorDacl, SetFileSecurityW, ACL,
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    };

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    /// The file's self-relative security descriptor holding only its DACL,
    /// in a u64 buffer so the descriptor is suitably aligned.
    fn dacl_descriptor(path: &Path) -> io::Result<Vec<u64>> {
        let path = wide(path);
        let mut needed = 0u32;
        // SAFETY: a null buffer with length 0 queries the needed size.
        unsafe {
            GetFileSecurityW(
                path.as_ptr(),
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: the buffer holds at least `needed` bytes.
        let read = unsafe {
            GetFileSecurityW(
                path.as_ptr(),
                DACL_SECURITY_INFORMATION,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(buffer)
    }

    /// The DACL's raw bytes, or `None` for a missing (null) DACL.
    fn dacl_bytes(descriptor: &mut [u64]) -> io::Result<Option<Vec<u8>>> {
        let mut present = 0;
        let mut defaulted = 0;
        let mut acl: *mut ACL = std::ptr::null_mut();
        // SAFETY: the descriptor buffer was filled by GetFileSecurityW.
        let ok = unsafe {
            GetSecurityDescriptorDacl(
                descriptor.as_mut_ptr().cast(),
                &mut present,
                &mut acl,
                &mut defaulted,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if present == 0 || acl.is_null() {
            return Ok(None);
        }
        // SAFETY: `acl` points into the descriptor buffer and spans AclSize
        // bytes, as the ACL header states.
        let bytes = unsafe {
            let size = usize::from((*acl).AclSize);
            std::slice::from_raw_parts(acl.cast::<u8>(), size).to_vec()
        };
        Ok(Some(bytes))
    }

    pub(super) fn matches(source: &Path, target: &Path) -> io::Result<bool> {
        Ok(
            dacl_bytes(&mut dacl_descriptor(source)?)?
                == dacl_bytes(&mut dacl_descriptor(target)?)?,
        )
    }

    /// Give `target` the DACL of `source`, protected from inheritance, then
    /// read it back. Fails unless the two DACLs are byte-for-byte equal.
    pub(super) fn copy_protected(source: &Path, target: &Path) -> io::Result<()> {
        let mut descriptor = dacl_descriptor(source)?;
        let wanted = dacl_bytes(&mut descriptor)?;
        let target_wide = wide(target);
        // SAFETY: the buffer holds the self-relative descriptor read above.
        let set = unsafe {
            SetFileSecurityW(
                target_wide.as_ptr(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor.as_mut_ptr().cast(),
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        if dacl_bytes(&mut dacl_descriptor(target)?)? != wanted {
            return Err(io::Error::other("the copied DACL did not read back equal"));
        }
        Ok(())
    }
}

/// Private copies of a file's original bytes, kept only while an in-place
/// write is in progress. A crash mid-write leaves the copy behind, named after
/// the file, so the next write to that file reports where the bytes are.

mod source_recovery {
    use std::fs::File;
    use std::io::{self, Write};
    use std::path::Path;

    use aft_base::held_entry::HeldEntry;

    const PREFIX: &str = ".aft-source-";
    const SUFFIX: &str = ".orig";
    /// Hex digits in the random part of a recovery copy's name.
    const RANDOM_LEN: usize = 32;
    /// Keep recovery names within common 255-byte file name limits.
    const MAX_NAMED_LEN: usize = 200;

    /// The raw bytes of a file name: Unix bytes as stored, Windows UTF-16
    /// code units in little-endian order.
    fn name_bytes(name: &std::ffi::OsStr) -> Vec<u8> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            name.as_bytes().to_vec()
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            name.encode_wide().flat_map(u16::to_le_bytes).collect()
        }
        #[cfg(not(any(unix, windows)))]
        {
            name.to_string_lossy().into_owned().into_bytes()
        }
    }

    /// The part of a recovery name that identifies its file. Creation and
    /// lookup both use it. A short UTF-8 name is kept readable; a longer or
    /// non-UTF-8 name becomes a hash of its bytes.
    fn file_identifier(destination: &Path) -> Option<String> {
        let name = destination.file_name()?;
        Some(match name.to_str() {
            Some(text) if text.len() <= MAX_NAMED_LEN => text.to_owned(),
            _ => {
                let hash = blake3::hash(&name_bytes(name));
                format!("name-hash-{}", &hash.to_hex()[..32])
            }
        })
    }

    fn copy_name(destination: &Path, random: &str) -> String {
        match file_identifier(destination) {
            Some(identifier) => format!("{PREFIX}{random}-{identifier}{SUFFIX}"),
            None => format!("{PREFIX}{random}{SUFFIX}"),
        }
    }

    /// Warnings for recovery copies an interrupted earlier write of this file
    /// left behind; the new write does not touch them.
    pub(super) fn leftover_copy_warnings(destination: &HeldEntry) -> Vec<String> {
        let Some(identifier) = file_identifier(destination.shown()) else {
            return Vec::new();
        };
        let tail = format!("-{identifier}{SUFFIX}");
        destination
            .sibling_names()
            .into_iter()
            .filter(|name| {
                name.to_str()
                    .and_then(|entry| entry.strip_prefix(PREFIX))
                    .and_then(|entry| entry.strip_suffix(&tail))
                    .is_some_and(|random| {
                        random.len() == RANDOM_LEN
                            && random.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
            })
            .map(|copy| {
                format!(
                    "recovery_copy_found: {} holds the bytes {} had before an earlier write was interrupted; this write did not use or remove it",
                    destination.shown().with_file_name(copy).display(),
                    destination.shown().display()
                )
            })
            .collect()
    }

    /// Create the copy readable only by its owner (Unix mode 0600, no
    /// inherited macOS ACL entries; on Windows the original file's DACL,
    /// protected from inheritance), then write and sync it and its directory.
    pub(super) fn save(destination: &HeldEntry, bytes: &[u8]) -> io::Result<HeldEntry> {
        let copy = destination.sibling(copy_name(destination.shown(), &super::random_suffix()?));
        let mut file = copy.create_new(Some(0o600))?;
        let prepared = (|| {
            make_private(destination, &copy, &file)?;
            file.write_all(bytes)?;
            aft_store::sync::sync_all(&file, copy.shown())?;
            copy.sync_folder();
            Ok(())
        })();
        if let Err(error) = prepared {
            drop(file);
            let _ = copy.remove_file();
            return Err(error);
        }
        Ok(copy)
    }

    /// Remove a copy once the new bytes are safely written.
    pub(super) fn discard(copy: &HeldEntry) {
        let _ = copy.remove_file();
    }

    #[cfg(target_os = "macos")]
    fn make_private(_destination: &HeldEntry, _copy: &HeldEntry, file: &File) -> io::Result<()> {
        super::source_replacement::xattrs::clear_extended_acl(file)
    }

    /// Mode 0600 already limits a Linux default ACL to the owner, because a
    /// new file's ACL mask comes from the requested group bits.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn make_private(_destination: &HeldEntry, _copy: &HeldEntry, _file: &File) -> io::Result<()> {
        Ok(())
    }

    /// Give the copy the original's DACL, protected so the directory's
    /// inheritable entries cannot widen it.
    #[cfg(windows)]
    fn make_private(destination: &HeldEntry, copy: &HeldEntry, _file: &File) -> io::Result<()> {
        super::windows_dacl::copy_protected(&destination.location(), &copy.location())
    }

    #[cfg(not(any(unix, windows)))]
    fn make_private(_destination: &HeldEntry, _copy: &HeldEntry, _file: &File) -> io::Result<()> {
        Err(io::Error::other(
            "no private file permissions on this platform",
        ))
    }
}

/// Convert 0-indexed line/col to a byte offset within `source`.
///
/// Tree-sitter columns are byte-indexed within the line, so `col` is a byte
/// offset from the start of the line (not a character offset).
///
/// Walks LF-delimited segments so a lone carriage return remains line content.
/// CRLF line endings still advance past both bytes. Returns `source.len()` if
/// `line` is beyond the end of the file.

pub fn line_col_to_byte(source: &str, line: u32, col: u32) -> usize {
    let target_line = line as usize;
    let mut line_start = 0usize;

    for (index, segment) in source.split_inclusive('\n').enumerate() {
        let line_with_possible_cr = segment.strip_suffix('\n').unwrap_or(segment);
        let line_text = if segment.ends_with("\r\n") {
            line_with_possible_cr
                .strip_suffix('\r')
                .unwrap_or(line_with_possible_cr)
        } else {
            line_with_possible_cr
        };

        if index == target_line {
            return line_start + (col as usize).min(line_text.len());
        }
        line_start += segment.len();
        #[cfg(any(test, feature = "test-support"))]
        LINE_OFFSET_BYTES_SCANNED.with(|count| count.set(count.get() + segment.len()));
    }

    source.len()
}

/// Byte starts shared by all line-range edits against one captured source.

#[doc(hidden)]
pub struct LineOffsets {
    starts: Vec<usize>,
    source_len: usize,
}

impl LineOffsets {
    #[doc(hidden)]
    pub fn new(source: &str) -> Self {
        let mut start = 0;
        let starts = source
            .split_inclusive('\n')
            .map(|segment| {
                let offset = start;
                start += segment.len();
                #[cfg(any(test, feature = "test-support"))]
                LINE_OFFSET_BYTES_SCANNED.with(|count| count.set(count.get() + segment.len()));
                offset
            })
            .collect();
        Self {
            starts,
            source_len: source.len(),
        }
    }
    #[doc(hidden)]
    pub fn line_count(&self) -> usize {
        self.starts.len()
    }
    #[doc(hidden)]
    pub fn offset(&self, line: usize) -> usize {
        self.starts.get(line).copied().unwrap_or(self.source_len)
    }
}

#[doc(hidden)]
pub fn validate_byte_range(source: &str, start: usize, end: usize) -> Result<(), AftError> {
    if start > end {
        return Err(AftError::InvalidRequest {
            message: format!(
                "invalid byte range [{}..{}): start must be <= end",
                start, end
            ),
        });
    }
    if end > source.len() {
        return Err(AftError::InvalidRequest {
            message: format!(
                "invalid byte range [{}..{}): end exceeds source length {}",
                start,
                end,
                source.len()
            ),
        });
    }
    if !source.is_char_boundary(start) {
        return Err(AftError::InvalidRequest {
            message: format!(
                "invalid byte range [{}..{}): start is not a char boundary",
                start, end
            ),
        });
    }
    if !source.is_char_boundary(end) {
        return Err(AftError::InvalidRequest {
            message: format!(
                "invalid byte range [{}..{}): end is not a char boundary",
                start, end
            ),
        });
    }
    Ok(())
}

/// Replace bytes in `[start..end)` with `replacement`.
///
/// Returns an error if the range is invalid or does not align to UTF-8 char boundaries.

pub fn replace_byte_range(
    source: &str,
    start: usize,
    end: usize,
    replacement: &str,
) -> Result<String, AftError> {
    validate_byte_range(source, start, end)?;

    let mut result = String::with_capacity(
        source.len().saturating_sub(end.saturating_sub(start)) + replacement.len(),
    );
    result.push_str(&source[..start]);
    result.push_str(replacement);
    result.push_str(&source[end..]);
    Ok(result)
}

/// Validate syntax of a file using a fresh FileParser (D023).
///
/// Returns `Ok(Some(true))` if syntax is valid, `Ok(Some(false))` if there are
/// parse errors, and `Ok(None)` if the language is unsupported.

pub fn validate_syntax(path: &Path) -> Result<Option<bool>, AftError> {
    validate_syntax_with_parser(&mut FileParser::new(), path)
}

/// [`validate_syntax`] through a caller-owned parser. The parsed tree stays in
/// that parser's tree cache, so a caller that extracts symbols from the same
/// file next reuses it instead of parsing the file a second time.

pub fn validate_syntax_with_parser(
    parser: &mut FileParser,
    path: &Path,
) -> Result<Option<bool>, AftError> {
    match parser.parse(path) {
        Ok((tree, _lang)) => Ok(Some(!tree.root_node().has_error())),
        Err(AftError::InvalidRequest { .. }) => {
            // Unsupported language — not an error, just can't validate
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Validate syntax of an in-memory string without touching disk.
///
/// Uses a worker-local reusable parser to validate the proposed content.
/// Returns `None` if the syntax cannot be checked, `Some(true)` for valid,
/// and `Some(false)` for invalid.

pub fn validate_syntax_str(content: &str, path: &Path) -> Option<bool> {
    let lang = detect_language(path)?;
    if lang == LangId::Markdown {
        return None;
    }
    let tree = parse_source_with_cached_parser(path, content, lang).ok()?;
    tree_syntax_error_line(&tree, content, lang)
        .ok()
        .map(|line| line.is_none())
}

/// Check a file an edit just wrote. Downloaded grammars are local-only;
/// Python also needs the indentation check that a tree-sitter tree can miss.

#[doc(hidden)]
pub fn check_edited_file_syntax(path: &Path) -> Result<SyntaxVerdict, AftError> {
    if dynamic_language_for_extension(path, true).is_none() {
        let lang = detect_language(path);
        if matches!(lang, None | Some(LangId::Markdown)) {
            return Ok(SyntaxVerdict::default());
        }
        if !lang.is_some_and(c_preprocessor::applies) {
            let valid = validate_syntax(path)?;
            if valid != Some(true) || lang != Some(LangId::Python) {
                return Ok(SyntaxVerdict {
                    valid,
                    skipped_reason: None,
                });
            }
        }
    }
    let source = read_edit_text(path).map_err(|error| AftError::IoError {
        path: path.display().to_string(),
        message: error.to_string(),
    })?;
    Ok(check_edited_source_syntax(path, &source))
}

/// 1-based line of the first syntax error in a parsed edit result, or `None`
/// when the result is valid. Returns a skip reason when a C-family grammar
/// cannot judge conditional code. A Python tree with no ERROR or MISSING
/// nodes still needs an indentation check before it can count as valid.

fn tree_syntax_error_line(
    tree: &tree_sitter::Tree,
    source: &str,
    lang: LangId,
) -> Result<Option<usize>, &'static str> {
    let root = tree.root_node();
    if root.has_error() {
        if c_preprocessor::applies(lang) {
            return c_preprocessor::first_unconditional_error_line(root, source)
                .map(Some)
                .ok_or("preprocessor_conditional");
        }
        // `has_error` guarantees an ERROR or MISSING node; line 1 is only a
        // fallback that the walk never reaches.
        return Ok(Some(first_syntax_error_line(root).unwrap_or(1)));
    }
    if lang == LangId::Python {
        return Ok(python_indent::first_indentation_error_line(tree, source));
    }
    Ok(None)
}

/// Check if the caller requested diff info in the response.
///
/// `include_diff` yields a compact counts-only diff (`additions`/`deletions`),
/// which is what agent-facing/raw consumers should use — the payload does not
/// scale with file size. Full before/after content requires the separate
/// `include_diff_content` flag (UI metadata only); see [`wants_diff_content`].

pub fn wants_diff(params: &serde_json::Value) -> bool {
    params
        .get("include_diff")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || wants_diff_content(params)
}

/// Check if the caller requested the full before/after file contents in the
/// diff. This is for UI rendering only (e.g. the OpenCode/Pi plugins building a
/// diff view in tool metadata) and is deliberately NOT the default: full
/// content makes the response scale with file size, not edit size, which floods
/// agent context on large files. Agent-facing/raw consumers should pass
/// `include_diff` (counts only) instead.

pub fn wants_diff_content(params: &serde_json::Value) -> bool {
    params
        .get("include_diff_content")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Check whether the caller requested an internal, side-effect-free preview.
///
/// This is deliberately a wire-only flag used by host integrations before they
/// ask for edit approval. It is not exposed in any agent-facing tool schema.

pub fn wants_preview(params: &serde_json::Value) -> bool {
    params
        .get("preview")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// A shared byte-to-line map and borrowed context lines for ambiguity payloads.
/// Line endings follow `str::lines`, while offsets count every LF byte.

#[doc(hidden)]
pub struct SourceLineIndex<'a> {
    starts: Vec<usize>,
    lines: Vec<&'a str>,
}

impl<'a> SourceLineIndex<'a> {
    #[doc(hidden)]
    pub fn new(source: &'a str) -> Self {
        #[cfg(any(test, feature = "test-support"))]
        A03_LINE_INDEX_PASSES.with(|count| count.set(count.get() + 1));
        let mut starts = vec![0];
        let mut lines = Vec::new();
        let mut offset = 0;
        for chunk in source.split_inclusive('\n') {
            let line = if let Some(line) = chunk.strip_suffix('\n') {
                line.strip_suffix('\r').unwrap_or(line)
            } else {
                chunk
            };
            lines.push(line);
            offset += chunk.len();
            if chunk.ends_with('\n') {
                starts.push(offset);
            }
        }
        Self { starts, lines }
    }

    #[doc(hidden)]
    pub fn line_at(&self, byte: usize) -> usize {
        self.starts
            .partition_point(|start| *start <= byte)
            .saturating_sub(1)
    }

    /// The lines from `margin` before `line` to `margin` after it, joined
    /// with LF. Each line longer than
    /// [`crate::fuzzy_match::NEAREST_MISS_LINE_CHARS`] characters is shortened
    /// around a middle `…`, so one context row stays small even on a long
    /// generated or minified line that many matches share.
    #[doc(hidden)]
    pub fn context(&self, line: usize, margin: usize) -> String {
        let start = line.saturating_sub(margin).min(self.lines.len());
        let end = line
            .saturating_add(margin)
            .saturating_add(1)
            .min(self.lines.len());
        self.lines[start..end]
            .iter()
            .map(|line| crate::fuzzy_match::shorten_diagnostic_line(line))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The regular-file capture and identity associated with a handler's source.
/// Reuse is conditional on live identity; symlinks and platforms without strong
/// version evidence retain the path-reading pipeline.

#[doc(hidden)]
pub struct EditObservation {
    capture: Option<crate::backup::CapturedRegularFile>,
    version: Option<crate::backup::DiskFileVersion>,
    expected: mutation::Version,
    exact_bytes: bool,
}

#[doc(hidden)]
pub mod mutation;

impl EditObservation {
    /// Retain the metadata and exact bytes from a checked document handle.
    #[doc(hidden)]
    pub fn from_opened_document(
        path: &Path,
        metadata: std::fs::Metadata,
        identity: crate::file_identity::FileIdentity,
        bytes: std::sync::Arc<[u8]>,
    ) -> Result<Self, AftError> {
        let expected = mutation::Version::existing(path, std::sync::Arc::clone(&bytes));
        expected.confirm_opened_identity(path, identity)?;
        Ok(Self {
            capture: Some(crate::backup::CapturedRegularFile::from_opened(
                metadata, bytes,
            )),
            version: None,
            expected,
            exact_bytes: true,
        })
    }

    #[doc(hidden)]
    pub fn check(&self, path: &Path) -> Result<(), AftError> {
        if self.exact_bytes {
            self.expected.check_exact_bytes(path)
        } else {
            self.expected.check(path)
        }
    }
    /// The version of the file that was read.
    #[doc(hidden)]
    pub fn seen(&self) -> &mutation::Version {
        &self.expected
    }
    #[doc(hidden)]
    pub fn missing(path: &Path) -> Self {
        Self {
            capture: None,
            version: None,
            expected: mutation::Version::missing(path),
            exact_bytes: false,
        }
    }
}

#[doc(hidden)]
pub fn read_edit_source(path: &Path) -> std::io::Result<(String, EditObservation)> {
    let (bytes, observation) = read_edit_bytes(path)?;
    text_target::require_text(path, &bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let text = std::str::from_utf8(&bytes)
        .expect("text target was checked")
        .to_owned();
    Ok((text, observation))
}

/// Observe the same bounded HDL source that the structural matcher reads.
#[doc(hidden)]
pub fn read_hdl_edit_source(path: &Path) -> std::io::Result<(String, EditObservation)> {
    let mut expected = mutation::Version::existing(path, std::sync::Arc::from([]));
    let text = crate::parser::read_source(path)?;
    expected.set_bytes(std::sync::Arc::from(text.as_bytes()));
    Ok((
        text,
        EditObservation {
            capture: None,
            version: None,
            expected,
            exact_bytes: false,
        },
    ))
}

#[doc(hidden)]
pub fn read_edit_bytes(path: &Path) -> std::io::Result<(std::sync::Arc<[u8]>, EditObservation)> {
    let mut expected = mutation::Version::existing(path, std::sync::Arc::from([]));
    let before = crate::backup::DiskFileVersion::of_path(path);
    let (bytes, capture) = match crate::backup::CapturedRegularFile::read(path)? {
        Some(capture) => (capture.shared_bytes(), Some(capture)),
        None => {
            #[cfg(any(test, feature = "test-support"))]
            A03_HANDLER_READS.with(|count| count.set(count.get() + 1));
            (mutation::read_regular(path)?.into(), None)
        }
    };
    let version =
        before.filter(|version| Some(*version) == crate::backup::DiskFileVersion::of_path(path));
    expected.set_bytes(std::sync::Arc::clone(&bytes));
    Ok((
        bytes,
        EditObservation {
            capture,
            version,
            expected,
            exact_bytes: false,
        },
    ))
}

#[doc(hidden)]
pub fn auto_backup_observed(
    backup: &dyn BackupSnapshots,
    session: &str,
    path: &Path,
    description: &str,
    op_id: Option<&str>,
    observation: &EditObservation,
) -> Result<Option<String>, AftError> {
    mutation::before_check(path);
    let _locks = mutation::lock_files(&[path]);
    observation.expected.check(path)?;
    observation.expected.require_text(path)?;
    snapshot_observed_admitted(backup, session, path, description, op_id, observation)
}

/// Snapshot the compared file as bytes; the caller holds its mutation lock.
#[doc(hidden)]
pub fn snapshot_observed_admitted(
    backup: &dyn BackupSnapshots,
    session: &str,
    path: &Path,
    description: &str,
    op_id: Option<&str>,
    observation: &EditObservation,
) -> Result<Option<String>, AftError> {
    let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Backup);
    let started = std::time::Instant::now();
    crate::backup::latency::take();
    let result = backup.snapshot_observed(
        SnapshotRequest {
            session,
            path,
            description,
            op_id,
            capture: observation.capture.as_ref(),
        },
        &|| observation.check(path),
    )?;
    log_slow_backup(started, path);
    result
}

/// Log where a slow backup phase spent its time; see
/// [`crate::backup::latency::log_if_slow`].

fn log_slow_backup(started: std::time::Instant, path: &Path) {
    crate::backup::latency::log_if_slow(
        "backup",
        &crate::backup::latency::Part::BACKUP,
        started.elapsed(),
        path,
    );
}

#[doc(hidden)]
pub struct ObservedFinalText {
    text: String,
    version: Option<crate::backup::DiskFileVersion>,
}

impl ObservedFinalText {
    fn read(path: &Path) -> Option<Self> {
        let before = crate::backup::DiskFileVersion::of_path(path);
        let text = read_edit_text(path).ok()?;
        let version = before
            .filter(|version| Some(*version) == crate::backup::DiskFileVersion::of_path(path));
        Some(Self { text, version })
    }
}

pub(crate) fn read_edit_text(path: &Path) -> std::io::Result<String> {
    #[cfg(any(test, feature = "test-support"))]
    A03_HANDLER_READS.with(|count| count.set(count.get() + 1));
    mutation::read_regular_text(path)
}

/// Render a reference patch for size-limited GitHub comment bodies and tests.
/// File responses must use [`DiffBudget`] instead of this unbounded renderer.

#[doc(hidden)]
pub fn build_unbounded_unified_diff(file: &str, before: &str, after: &str) -> String {
    let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Diff);
    if before == after {
        return format!(
            "Index: {file}
===================================================================
--- {file}
+++ {file}
"
        );
    }

    let text_diff = construct_diff(before, after);
    let patch = text_diff.unified_diff().header(file, file).to_string();
    format!(
        "Index: {file}
===================================================================
{patch}"
    )
}

/// The answer to an `edit` whose new text equals the text it matched: done,
/// with nothing written and no undo state recorded.
pub fn unchanged_edit_response(id: &str, file: &str) -> crate::protocol::Response {
    crate::protocol::Response::success(
        id,
        serde_json::json!({ "file": file, "no_op": true, "nothing_written": true }),
    )
}

/// Reject an identical `write` or an empty append before writing or recording
/// undo state.
pub fn no_change_response(id: &str) -> crate::protocol::Response {
    crate::protocol::Response::error(
        id,
        "no_change",
        "No change: the replacement is identical to the existing text.",
    )
}

/// Supply the unified patch consumed by host diff views, independently of diff counts.

pub fn attach_mutation_diff(result: &mut serde_json::Value, file: &str, before: &str, after: &str) {
    let mut budget = DiffBudget::new(1);
    result["metadata"] = serde_json::json!({ "diff": budget.render(file, before, after) });
    budget.finish(result);
}

/// Attach the standard preview diff fields to a command response payload.

pub fn attach_preview_diff(
    result: &mut serde_json::Value,
    params: &serde_json::Value,
    file: &str,
    before: &str,
    after: &str,
) {
    let mut budget = DiffBudget::new(2);
    let (patch, info) = response_diff(params, file, before, after, &mut budget);
    result["metadata"] = serde_json::json!({ "diff": patch });
    result["preview"] = serde_json::json!(true);
    result["diff"] = info;
    result["preview_diff"] = serde_json::json!(patch);
    budget.finish(result);
}

/// Total rendered diff bytes across all copies in a response. Even sixfold JSON
/// escaping leaves ample room below the smallest transport's 3 MiB body limit.

#[doc(hidden)]
pub const DIFF_RESPONSE_BUDGET: usize = 128 * 1024;

#[doc(hidden)]
pub const DIFF_OMITTED_NOTICE: &str = "Diff preview omitted: exceeds the response budget.";

/// One allowance shared by every file in a reply, including duplicate host fields.

#[doc(hidden)]
pub struct DiffBudget {
    pub(crate) remaining: usize,
    copies: usize,
    pub(crate) omitted: bool,
}

impl DiffBudget {
    #[doc(hidden)]
    pub fn new(copies: usize) -> Self {
        assert!(copies > 0);
        Self {
            remaining: DIFF_RESPONSE_BUDGET,
            copies,
            omitted: false,
        }
    }

    #[doc(hidden)]
    pub fn render(&mut self, file: &str, before: &str, after: &str) -> Option<String> {
        if self.omitted {
            return None;
        }
        self.render_diff(file, before == after, &construct_diff(before, after))
    }

    fn render_diff<'a>(
        &mut self,
        file: &str,
        unchanged: bool,
        diff: &'a similar::TextDiff<'a, 'a, 'a, str>,
    ) -> Option<String> {
        use std::fmt::Write;
        if self.omitted {
            return None;
        }
        let mut sink = BoundedDiffText {
            text: String::new(),
            limit: self.remaining / self.copies,
        };
        // Display streams hunks and lines into the sink. Its first rejected
        // chunk stops the iterator, without allocating the rest of a deletion.
        let rendered = write!(
            sink,
            "Index: {file}\n===================================================================\n"
        )
        .and_then(|()| {
            if unchanged {
                write!(sink, "--- {file}\n+++ {file}\n")
            } else {
                write!(sink, "{}", diff.unified_diff().header(file, file))
            }
        });
        if rendered.is_err() {
            self.omitted = true;
            return None;
        }
        self.remaining -= sink.text.len() * self.copies;
        Some(sink.text)
    }

    /// Charge aggregate separators as well as the individual rendered patches.
    #[doc(hidden)]
    pub fn separator(&mut self, text: &mut String, separator: &str) {
        let bytes = separator.len().saturating_mul(self.copies);
        if self.omitted || bytes > self.remaining {
            self.omitted = true;
        } else {
            self.remaining -= bytes;
            text.push_str(separator);
        }
    }

    /// A partial preview could hide the destructive file. Omit all diff text
    /// together, retaining every outcome and count and one explicit notice.
    #[doc(hidden)]
    pub fn finish(&self, result: &mut serde_json::Value) {
        if !self.omitted {
            return;
        }
        result["diff_preview_omitted"] = serde_json::json!(true);
        if let Some(object) = result.as_object_mut() {
            object.remove("preview_diff");
        }
        // Before/after sidecars are another rendering of the omitted preview.
        fn counts_only(diff: &mut serde_json::Value) {
            if let Some(diff) = diff.as_object_mut() {
                let before = diff.remove("before");
                let after = diff.remove("after");
                if before.is_some() || after.is_some() {
                    diff.insert("truncated".to_owned(), serde_json::json!(true));
                }
            }
        }
        if let Some(diff) = result.get_mut("diff") {
            counts_only(diff);
        }
        if let Some(files) = result.get_mut("files").and_then(|v| v.as_array_mut()) {
            for file in files {
                if let Some(diff) = file.get_mut("diff") {
                    counts_only(diff);
                }
            }
        }
        if let Some(metadata) = result.get_mut("metadata").and_then(|v| v.as_object_mut()) {
            metadata.remove("diff");
            if let Some(files) = metadata.get_mut("files").and_then(|v| v.as_array_mut()) {
                for file in files {
                    if let Some(file) = file.as_object_mut() {
                        file.remove("patch");
                    }
                }
            }
        }
    }
}

pub(crate) struct BoundedDiffText {
    pub(crate) text: String,
    pub(crate) limit: usize,
}

impl std::fmt::Write for BoundedDiffText {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        if text.len() > self.limit.saturating_sub(self.text.len()) {
            return Err(std::fmt::Error);
        }
        self.text.push_str(text);
        Ok(())
    }
}

/// Longest a line diff may search for a minimal edit script. Past it,
/// `similar` stops refining and returns a diff that is still correct but
/// coarser (larger replaced blocks), so a pathological before/after pair
/// cannot stall an edit's reply. Measured diffs of 7,000 changed lines take
/// about half a second, so ordinary edits never reach it.

const DIFF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub(crate) static REPORTED_FILES: std::cell::RefCell<Option<Vec<(String, &'static str)>>> =
        const { std::cell::RefCell::new(None) };
}

#[doc(hidden)]
pub fn construct_diff<'a>(before: &'a str, after: &'a str) -> similar::TextDiff<'a, 'a, 'a, str> {
    #[cfg(test)]
    if let Some(timeout) = DIFF_TIMEOUT_OVERRIDE.with(std::cell::Cell::get) {
        return construct_diff_with_timeout(before, after, timeout);
    }
    construct_diff_with_timeout(before, after, DIFF_TIMEOUT)
}

fn construct_diff_with_timeout<'a>(
    before: &'a str,
    after: &'a str,
    timeout: std::time::Duration,
) -> similar::TextDiff<'a, 'a, 'a, str> {
    #[cfg(any(test, feature = "test-support"))]
    A03_DIFF_CONSTRUCTIONS.with(|count| count.set(count.get() + 1));
    let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Diff);
    similar::TextDiff::configure()
        .timeout(timeout)
        .diff_lines(before, after)
}

fn counts_from_diff<'a>(diff: &similar::TextDiff<'a, 'a, 'a, str>) -> (usize, usize) {
    use similar::ChangeTag;
    let mut additions = 0usize;
    let mut deletions = 0usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => additions += 1,
            ChangeTag::Delete => deletions += 1,
            ChangeTag::Equal => {}
        }
    }
    (additions, deletions)
}

fn diff_counts(before: &str, after: &str) -> (usize, usize) {
    counts_from_diff(&construct_diff(before, after))
}

#[doc(hidden)]
pub fn response_diff(
    params: &serde_json::Value,
    file: &str,
    before: &str,
    after: &str,
    budget: &mut DiffBudget,
) -> (Option<String>, serde_json::Value) {
    let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Diff);
    let diff = construct_diff(before, after);
    let (additions, deletions) = counts_from_diff(&diff);
    let patch = budget.render_diff(file, before == after, &diff);
    let info = diff_info_from_counts(
        before,
        after,
        additions,
        deletions,
        wants_diff_content(params),
    );
    (patch, info)
}

/// Render the optional counts and the host patch from the same line diff.
/// Both representations describe one observed before/after pair.

#[doc(hidden)]
pub fn attach_edit_diff(
    result: &mut serde_json::Value,
    params: &serde_json::Value,
    file: &str,
    before: &str,
    after: &str,
) {
    crate::edit::report_file(file, None, Some(before), Some(after), "modified");
    render_edit_diff(result, params, file, before, after);
}

/// Compute compact diff counts (additions/deletions) without echoing any file
/// content. This is the agent-facing default — the payload is constant-size
/// regardless of how large the edited file is.

pub fn compute_diff_counts(before: &str, after: &str) -> serde_json::Value {
    let (additions, deletions) = diff_counts(before, after);
    serde_json::json!({
        "additions": additions,
        "deletions": deletions,
    })
}

/// Pick the right diff shape for a response based on request flags.
///
/// Default (`include_diff`): compact counts only — constant-size payload that
/// never floods agent context. Full before/after content is returned only when
/// the caller explicitly opts in with `include_diff_content` (UI metadata path).

pub fn compute_diff_for_response(
    params: &serde_json::Value,
    before: &str,
    after: &str,
) -> serde_json::Value {
    if wants_diff_content(params) {
        compute_diff_info(before, after)
    } else {
        compute_diff_counts(before, after)
    }
}

/// Compute diff info between before/after content for UI metadata.
/// Returns a JSON value with before, after, additions, deletions.
/// For files >512KB, omits full content and returns only counts.

pub fn compute_diff_info(before: &str, after: &str) -> serde_json::Value {
    let (additions, deletions) = diff_counts(before, after);
    diff_info_from_counts(before, after, additions, deletions, true)
}

fn diff_info_from_counts(
    before: &str,
    after: &str,
    additions: usize,
    deletions: usize,
    full: bool,
) -> serde_json::Value {
    if !full {
        return serde_json::json!({"additions": additions, "deletions": deletions});
    }
    // For large files, skip sending full content to avoid bloating JSON
    let size_limit = 512 * 1024; // 512KB
    if before.len() > size_limit || after.len() > size_limit {
        serde_json::json!({
            "additions": additions,
            "deletions": deletions,
            "truncated": true,
        })
    } else {
        serde_json::json!({
            "before": before,
            "after": after,
            "additions": additions,
            "deletions": deletions,
        })
    }
}

/// Snapshot the file into the backup store before mutation, scoped to a session.
///
/// Returns `Ok(Some(backup_id))` if the file existed and was backed up,
/// `Ok(None)` if the file doesn't exist (new file creation).
///
/// The `session` argument is the request-level session namespace (see
/// [`crate::protocol::RawRequest::session`]). Snapshots created by one session
/// are not visible from another, which is what keeps undo state isolated in
/// a shared-bridge setup (issue #14).
///
/// Drops the RefCell borrow before returning (D029).

pub fn auto_backup(
    backup: &dyn BackupSnapshots,
    session: &str,
    path: &Path,
    description: &str,
    op_id: Option<&str>,
) -> Result<Option<String>, AftError> {
    if std::fs::symlink_metadata(path).is_err() {
        return Ok(None);
    }
    let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Backup);
    let started = std::time::Instant::now();
    crate::backup::latency::take();
    let backup_id = backup.snapshot(SnapshotRequest {
        session,
        path,
        description,
        op_id,
        capture: None,
    });
    log_slow_backup(started, path);
    let backup_id = backup_id?;
    Ok(backup_id)
}

/// Attach the stable reason when an automatic snapshot for this mutation was skipped.

pub fn attach_backup_skipped_reason(
    result: &mut serde_json::Value,
    backup: &dyn BackupSnapshots,
    session: &str,
    op_id: &str,
    path: Option<&Path>,
) {
    let reason = backup.skipped_reason(session, op_id, path);
    if let (Some(object), Some(reason)) = (result.as_object_mut(), reason) {
        object.insert(
            "backup_skipped_reason".to_string(),
            serde_json::Value::String(reason.as_str().to_string()),
        );
    }
}

/// Persist a regular-file capture that was already freshness-checked while
/// creating the operation's rollback checkpoint.

#[doc(hidden)]
pub fn auto_backup_from_capture(
    backup: &dyn BackupSnapshots,
    session: &str,
    path: &Path,
    description: &str,
    op_id: Option<&str>,
    capture: &crate::backup::CapturedRegularFile,
) -> Result<Option<String>, AftError> {
    let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Backup);
    let started = std::time::Instant::now();
    crate::backup::latency::take();
    let backup_id = backup.snapshot(SnapshotRequest {
        session,
        path,
        description,
        op_id,
        capture: Some(capture),
    });
    log_slow_backup(started, path);
    let backup_id = backup_id?;
    Ok(backup_id)
}

/// Post-format excerpt of the region(s) the formatter reflowed, so the agent
/// can re-anchor its next edit on the real on-disk text instead of the text it
/// submitted. `None` on WriteResult when the formatter did not change the
/// applied edit (self-suppressing).

pub struct ReformattedExcerpt {
    /// Post-format text of the changed region(s), with ~2 lines of context,
    /// capped. Empty when `extensive` is true.
    pub text: String,
    /// True when the reflow exceeded the cap (whole-file reformat etc.) — too
    /// large to inline; the agent should re-read the file before re-anchoring.
    pub extensive: bool,
}

const REFORMATTED_EXCERPT_MAX_LINES: usize = 60;

const REFORMATTED_EXCERPT_MAX_BYTES: usize = 4096;

/// Compute a bounded post-format excerpt when `pre_format` (agent-applied edit)
/// differs from `post_format` (on-disk after formatting).

pub fn compute_reformatted_excerpt(
    pre_format: &str,
    post_format: &str,
) -> Option<ReformattedExcerpt> {
    if pre_format == post_format {
        return None;
    }

    use similar::DiffTag;

    let diff = construct_diff(pre_format, post_format);
    let post_lines: Vec<&str> = post_format.lines().collect();
    let mut collected: Vec<String> = Vec::new();
    let mut last_post_idx: Option<usize> = None;
    let mut byte_count = 0usize;
    let mut append_line = |collected: &mut Vec<String>, line: &str| {
        let next_bytes = byte_count.saturating_add(line.len()).saturating_add(1);
        if collected.len() >= REFORMATTED_EXCERPT_MAX_LINES
            || next_bytes > REFORMATTED_EXCERPT_MAX_BYTES
        {
            return false;
        }
        byte_count = next_bytes;
        #[cfg(test)]
        EXCERPT_COPIED_LINES.with(|count| count.set(count.get() + 1));
        collected.push(line.to_string());
        true
    };

    for group in diff.grouped_ops(2) {
        let mut group_start: Option<usize> = None;
        let mut group_end: Option<usize> = None;

        for op in group {
            let tag = op.tag();
            if tag == DiffTag::Delete {
                continue;
            }
            let new_range = op.new_range();
            if new_range.is_empty() {
                continue;
            }
            let start = new_range.start;
            let end = new_range.end.saturating_sub(1);
            group_start = Some(group_start.map_or(start, |s| s.min(start)));
            group_end = Some(group_end.map_or(end, |e| e.max(end)));
        }

        let (Some(start), Some(end)) = (group_start, group_end) else {
            continue;
        };

        if let Some(prev) = last_post_idx {
            if start > prev + 1 {
                if !append_line(&mut collected, "…") {
                    return Some(ReformattedExcerpt {
                        text: String::new(),
                        extensive: true,
                    });
                }
            }
        }

        for idx in start..=end {
            if idx < post_lines.len() {
                if !append_line(&mut collected, post_lines[idx]) {
                    return Some(ReformattedExcerpt {
                        text: String::new(),
                        extensive: true,
                    });
                }
            }
        }
        last_post_idx = Some(end);
    }

    Some(ReformattedExcerpt {
        text: collected.join("\n"),
        extensive: false,
    })
}

/// Result of the write → format → validate pipeline.
///
/// Returned by `write_format_validate` to give callers a single struct
/// with all post-write signals for the response JSON.

pub struct WriteResult {
    /// A specific rendering hint, never a Markdown parse verdict or rollback reason.
    pub markdown_table_advisory: Option<String>,
    /// Whether syntax validation passed. `None` for Markdown prose, unsupported
    /// languages, or unconfirmed syntax.
    pub syntax_valid: Option<bool>,
    /// Why a created file's compiler confirmation could not establish validity.
    pub syntax_skipped_reason: Option<&'static str>,
    /// 1-based line of the first parse error, set only when this call created
    /// the file and its confirmed syntax check failed. Such a file is kept on
    /// disk as written (there is nothing to roll back to), and the reply tells
    /// the agent where the error is.
    pub syntax_error_line: Option<usize>,
    /// Whether the file was auto-formatted.
    pub formatted: bool,
    /// Why formatting was skipped, if it was. Values: "unsupported_language",
    /// "no_formatter_configured", "formatter_not_installed", "formatter_excluded_path",
    /// "file_changed", "file_deleted", "timeout", "error".
    pub format_skipped_reason: Option<String>,
    /// Whether full validation was requested (controls whether validation_errors is included in response).
    pub validate_requested: bool,
    /// Structured type-checker errors (only populated when validate:"full" is requested).
    pub validation_errors: Vec<format::ValidationError>,
    /// Why validation was skipped, if it was. Values: "unsupported_language",
    /// "no_checker_configured", "checker_not_installed", "timeout", "error".
    pub validate_skipped_reason: Option<String>,
    /// True when the write+format+validate pipeline detected post-write
    /// invalid syntax against a previously-valid file and restored the
    /// pre-write content. The on-disk file is the original; `syntax_valid`
    /// reports the would-have-been-written status (Some(false)).
    pub rolled_back: bool,
    /// The syntax verdict did not authorize overwriting a later revision.
    pub(crate) rollback_skipped_reason: Option<&'static str>,
    /// Per-edit LSP diagnostics outcome (v0.17.3). Carries the verified-fresh
    /// diagnostics PLUS per-server status (pending/exited) so the response
    /// can report `complete: bool` honestly.
    ///
    /// `None` means the caller didn't request diagnostics OR the request
    /// was a fire-and-forget notify (no wait). `Some(outcome)` always
    /// reports diagnostics from servers that proved freshness against the
    /// post-edit document version.
    pub lsp_outcome: Option<std::sync::Arc<dyn ports::PostWriteDiagnostics + Send + Sync>>,
    /// Post-format excerpt when the formatter reflowed the applied edit.
    pub reformatted_excerpt: Option<ReformattedExcerpt>,
    /// What the formatter made of the written text, if that was put in.
    formatted_text: Option<String>,
    pub final_text: Option<ObservedFinalText>,
    /// Warnings from writing the file itself (see [`SourceWriteOutcome`]),
    /// added to the reply's `warnings` array.
    pub write_warnings: Vec<String>,
}

/// Render structured validation errors as a compact `line N: message` list for
/// an error message. Used by the refactor handlers when a write was rolled back.

pub fn format_validation_errors(errors: &[format::ValidationError]) -> String {
    errors
        .iter()
        .map(|e| format!("line {}: {}", e.line, e.message))
        .collect::<Vec<_>>()
        .join("; ")
}

impl WriteResult {
    #[doc(hidden)]
    pub fn for_append(
        syntax_valid: Option<bool>,
        syntax_skipped_reason: Option<&'static str>,
        syntax_error_line: Option<usize>,
        formatted: bool,
        format_skipped_reason: Option<String>,
        lsp_outcome: Option<std::sync::Arc<dyn ports::PostWriteDiagnostics + Send + Sync>>,
        reformatted_excerpt: Option<ReformattedExcerpt>,
    ) -> Self {
        Self {
            markdown_table_advisory: None,
            syntax_valid,
            syntax_skipped_reason,
            syntax_error_line,
            formatted,
            format_skipped_reason,
            validate_requested: false,
            validation_errors: Vec::new(),
            validate_skipped_reason: None,
            // Append does not run the shared syntax rollback pipeline.
            rolled_back: false,
            rollback_skipped_reason: None,
            lsp_outcome,
            formatted_text: None,
            final_text: None,
            write_warnings: Vec::new(),
            reformatted_excerpt,
        }
    }

    #[doc(hidden)]
    pub fn append_rollback_skipped_to(&self, result: &mut serde_json::Value) {
        if let Some(reason) = self.rollback_skipped_reason {
            result["rollback_skipped_reason"] = serde_json::json!(reason);
            result["rolled_back"] = serde_json::json!(false);
        }
    }

    #[doc(hidden)]
    pub fn rollback_skipped_reason(&self) -> Option<&'static str> {
        self.rollback_skipped_reason
    }

    /// Whether someone else deleted the file before it could be formatted.
    #[doc(hidden)]
    pub fn deleted_before_format(&self) -> bool {
        self.format_skipped_reason.as_deref() == Some("file_deleted")
    }

    /// The text that AFT itself left in the file, which `written` was written
    /// to: the formatter's result, if it was put in.
    #[doc(hidden)]
    pub fn text_left<'a>(&'a self, written: &'a str) -> &'a str {
        self.formatted_text.as_deref().unwrap_or(written)
    }

    /// What the reply's diff ends in when the file can't be read: nothing if
    /// the file was deleted before formatting, otherwise the text AFT wrote.
    #[doc(hidden)]
    pub fn text_if_unreadable<'a>(&self, written: &'a str) -> &'a str {
        if self.deleted_before_format() {
            ""
        } else {
            written
        }
    }

    /// Return the validated final text only while the live path still has the
    /// same identity. LSP notifications may wait, so response rendering checks
    /// again rather than assuming the file stayed unchanged during that wait.
    #[doc(hidden)]
    pub fn final_content(&mut self, path: &Path) -> Option<&str> {
        let current = crate::backup::DiskFileVersion::of_path(path);
        if !self
            .final_text
            .as_ref()
            .is_some_and(|observed| observed.version.is_some() && observed.version == current)
        {
            self.final_text = ObservedFinalText::read(path);
        }
        self.final_text
            .as_ref()
            .map(|observed| observed.text.as_str())
    }
    /// Append LSP diagnostics + per-server status to a response JSON
    /// object.
    ///
    /// v0.17.3 honest-reporting contract: when diagnostics were requested
    /// (`lsp_outcome.is_some()`), this ALWAYS emits `lsp_diagnostics: [...]`
    /// (even if empty) plus `lsp_complete: bool`, `lsp_pending_servers`,
    /// and `lsp_exited_servers`. Empty `lsp_diagnostics` no longer means
    /// "the field disappeared" — it means "we waited and got an explicit
    /// fresh-but-clean result, OR every expected server is in the pending/
    /// exited list (check `lsp_complete`)."
    ///
    /// When diagnostics were NOT requested (`lsp_outcome.is_none()`),
    /// nothing LSP-related is added — keeps the no-LSP edit path's response
    /// shape unchanged. `rolled_back` and any file-write warnings are always
    /// added.
    pub fn append_lsp_diagnostics_to(&self, result: &mut serde_json::Value) {
        result["rolled_back"] = serde_json::json!(self.rolled_back);
        if let Some(advisory) = &self.markdown_table_advisory {
            result["markdown_table_advisory"] = serde_json::json!(advisory);
        }
        self.append_write_warnings_to(result);

        let Some(outcome) = self.lsp_outcome.as_ref() else {
            return;
        };
        outcome.append_to(result);
    }

    /// Add file-write warnings to the reply's `warnings` array, keeping any
    /// warnings the handler already put there.
    #[doc(hidden)]
    pub fn append_write_warnings_to(&self, result: &mut serde_json::Value) {
        if self.write_warnings.is_empty() {
            return;
        }
        if !result["warnings"].is_array() {
            result["warnings"] = serde_json::json!([]);
        }
        if let Some(warnings) = result["warnings"].as_array_mut() {
            warnings.extend(
                self.write_warnings
                    .iter()
                    .cloned()
                    .map(serde_json::Value::from),
            );
        }
    }

    /// Append post-format reflow excerpt when the formatter changed the applied edit.
    pub fn append_reformatted_excerpt_to(&self, result: &mut serde_json::Value) {
        if let Some(excerpt) = &self.reformatted_excerpt {
            if excerpt.extensive {
                result["reformatted"] = serde_json::json!({ "extensive": true });
            } else {
                result["reformatted"] = serde_json::json!({ "text": excerpt.text });
            }
        }
    }

    /// Record where a file created by this call fails to parse. Reply
    /// renderers read `syntax_error_line` to tell the agent the new file was
    /// written even though it does not parse.
    pub fn append_created_syntax_error_to(&self, result: &mut serde_json::Value) {
        if let Some(line) = self.syntax_error_line {
            result[CREATED_SYNTAX_ERROR_LINE_FIELD] = serde_json::json!(line);
        }
        append_syntax_skipped_reason(result, self.syntax_skipped_reason);
    }
}

#[doc(hidden)]
pub fn syntax_unknown_notice(reason: &str) -> String {
    format!("Syntax check: unknown ({reason}); the new file was written, but its syntax could not be confirmed.")
}

#[doc(hidden)]
pub fn append_syntax_skipped_reason(result: &mut serde_json::Value, reason: Option<&str>) {
    if let Some(reason) = reason {
        result["syntax_skipped_reason"] = serde_json::json!(reason);
        if !result["warnings"].is_array() {
            result["warnings"] = serde_json::json!([]);
        }
        result["warnings"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!(syntax_unknown_notice(reason)));
    }
}

/// Response field carrying the 1-based first error line of a created file that
/// does not parse. Present only for files the call created.

#[doc(hidden)]
pub const CREATED_SYNTAX_ERROR_LINE_FIELD: &str = "syntax_error_line";

/// The reply line for a file this call created that does not parse. Every
/// reply path renders it through this function so the wording stays the same.

#[doc(hidden)]
pub fn created_file_syntax_error_notice(first_error_line: u64) -> String {
    format!(
        "Syntax check: the new file does not parse (first error near line {first_error_line}); it was written as given."
    )
}

/// The reply line for an edit whose file someone else changed or deleted before
/// it could be formatted, so the edit may be lost. `None` for every other
/// `format_skipped_reason`. `file` names the file in a reply that covers several.
#[doc(hidden)]
pub fn overtaken_edit_notice(
    format_skipped_reason: Option<&str>,
    file: Option<&str>,
) -> Option<String> {
    match format_skipped_reason? {
        "file_changed" => Some(format!(
            "{} changed before it could be formatted, so the newer version was kept. Read it before editing it again.",
            file.unwrap_or("The file")
        )),
        "file_deleted" => Some(format!(
            "{} was deleted before it could be formatted, so {} edit is gone.",
            file.unwrap_or("The file"),
            if file.is_some() { "its" } else { "the" }
        )),
        _ => None,
    }
}

#[cfg(test)]
thread_local! {
    /// Replaces [`DIFF_TIMEOUT`] for tests that compare the diff with an
    /// untimed reference: on a loaded machine a debug build can reach the
    /// real limit and return the coarser diff the limit exists for.
    static DIFF_TIMEOUT_OVERRIDE: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

/// Run `f` with a one-shot hook that fires on this thread when
/// [`write_format_validate`] has finished writing, formatting and
/// syntax-checking a file and is about to run the project type checker.
///
/// The standalone request loop runs edits on a worker thread under this hook
/// and waits for either the hook or the finished response. Everything before
/// the hook therefore keeps its inline ordering relative to other requests;
/// only the external checker wait (and the response assembly after it) runs
/// while the loop answers cheap requests such as `status`. The hook is
/// cleared when `f` returns, even by unwinding.

pub fn with_full_validation_start_hook<R>(hook: Box<dyn FnOnce()>, f: impl FnOnce() -> R) -> R {
    struct ClearHook;
    impl Drop for ClearHook {
        fn drop(&mut self) {
            let _ = FULL_VALIDATION_START_HOOK.try_with(|slot| slot.borrow_mut().take());
        }
    }

    FULL_VALIDATION_START_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
    let _clear = ClearHook;
    f()
}

/// Fire the hook installed by [`with_full_validation_start_hook`], if any.
/// Only the first checker run of a request fires it; later runs (multi-file
/// commands) find the slot empty.

fn notify_full_validation_start() {
    let hook = FULL_VALIDATION_START_HOOK
        .try_with(|slot| slot.borrow_mut().take())
        .ok()
        .flatten();
    if let Some(hook) = hook {
        hook();
    }
}

#[doc(hidden)]
pub fn full_validation_requested(config: &Config, params: &serde_json::Value) -> bool {
    params
        .get("validate")
        .and_then(|value| value.as_str())
        .or(config.validate_on_edit.as_deref())
        == Some("full")
}

/// Validate the completed multi-file operation, never its intermediate writes.
/// Call only after all writes succeeded and rollback is no longer needed.

#[doc(hidden)]
pub fn validate_written_files(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    paths: &[std::path::PathBuf],
    config: &Config,
    params: &serde_json::Value,
) -> Option<format::BatchValidation> {
    if paths.is_empty() || !full_validation_requested(config, params) {
        return None;
    }
    notify_full_validation_start();
    let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Validate);
    Some(checker_rewrites::reporting(paths, || {
        format::validate_full_batch(tool_policy, paths, config)
    }))
}

/// Keep validation on the session config even when formatting depends on the target.
pub struct WriteConfig<'a> {
    session: &'a Config,
    target_formatting: bool,
    language_link: Option<&'a Path>,
}

impl<'a> WriteConfig<'a> {
    pub fn for_target(session: &'a Config) -> Self {
        Self {
            session,
            target_formatting: true,
            language_link: None,
        }
    }

    /// Take the language from the name of `link`, which leads to the written
    /// file. For a file whose own name tells none, such as `store/3f2a` behind
    /// `app.ts`.
    pub fn with_language_of(mut self, link: Option<&'a Path>) -> Self {
        self.language_link = link;
        self
    }
}

impl<'a> From<&'a Config> for WriteConfig<'a> {
    fn from(session: &'a Config) -> Self {
        Self {
            session,
            target_formatting: false,
            language_link: None,
        }
    }
}

impl<'a> From<&'a std::sync::Arc<Config>> for WriteConfig<'a> {
    fn from(session: &'a std::sync::Arc<Config>) -> Self {
        Self::from(session.as_ref())
    }
}

/// Write content to disk, auto-format, then validate syntax.
///
/// This is the shared tail for all mutation commands. The pipeline order is:
/// 1. `fs::write` — persist content
/// 2. `auto_format` — run the project formatter on that content and install its
///    result, unless someone else changed the file meanwhile
/// 3. `validate_syntax` — parse the (potentially formatted) file
/// 4. `validate_full` — run type checker if requested by params or config
///
/// The `params` argument carries the original request parameters. When it
/// contains `"validate": "full"`, or config sets `validate_on_edit: "full"`,
/// the project's type checker is invoked after syntax validation and the
/// results are included in `WriteResult`.

pub fn write_format_validate(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    path: &Path,
    content: &str,
    config: &Config,
    params: &serde_json::Value,
) -> Result<WriteResult, AftError> {
    let locks = mutation::lock_files(&[path]);
    let seen = mutation::Version::read(path);
    write_format_validate_impl(
        tool_policy,
        path,
        content,
        config.into(),
        params,
        false,
        None,
        false,
        Some(locks),
        None,
        Expected::Version(&seen),
    )
}

/// Reuse the captured original only while its strong file identity still matches.
/// The file is replaced only if it is still the version in `observation`.

#[doc(hidden)]
pub fn write_format_validate_observed<'a>(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    path: &Path,
    content: &str,
    config: impl Into<WriteConfig<'a>>,
    params: &serde_json::Value,
    original: &str,
    observation: &EditObservation,
) -> Result<WriteResult, AftError> {
    write_format_validate_bytes_observed(
        tool_policy,
        path,
        content,
        config,
        params,
        Some(original),
        observation,
    )
}

#[doc(hidden)]
pub fn write_format_validate_bytes_observed<'a>(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    path: &Path,
    content: &str,
    config: impl Into<WriteConfig<'a>>,
    params: &serde_json::Value,
    original: Option<&str>,
    observation: &EditObservation,
) -> Result<WriteResult, AftError> {
    mutation::before_check(path);
    let locks = mutation::lock_files(&[path]);
    observation.expected.check(path)?;
    let pre = observation
        .capture
        .as_ref()
        .and(observation.version)
        .filter(|version| Some(*version) == crate::backup::DiskFileVersion::of_path(path))
        .and(original);
    write_format_validate_impl(
        tool_policy,
        path,
        content,
        config.into(),
        params,
        false,
        pre,
        false,
        Some(locks),
        None,
        Expected::Version(observation.seen()),
    )
}

/// The caller holds the writer locks for all affected files through the syntax
/// verdict. Hard-link aliases can share a lock key, so releasing and reacquiring
/// one while holding another would deadlock. Release the completed file before
/// any later checks or language-server work.
///
/// The locks only hold back other AFT calls, so the file is replaced only if it
/// is still the version `seen`, which `content` was made from.

#[doc(hidden)]
pub fn write_format_validate_admitted<'a>(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    path: &Path,
    content: &str,
    seen: &mutation::Version,
    config: impl Into<WriteConfig<'a>>,
    params: &serde_json::Value,
    created: bool,
    after_syntax: &dyn Fn(),
) -> Result<WriteResult, AftError> {
    write_format_validate_impl(
        tool_policy,
        path,
        content,
        config.into(),
        params,
        true,
        None,
        created,
        None,
        Some(after_syntax),
        Expected::Version(seen),
    )
}

/// Like `write_format_validate_admitted`, for the new file of a move: it keeps
/// the access metadata of `moved_from`, and does not replace a destination that
/// appeared after the caller checked it.
#[doc(hidden)]
pub fn create_format_validate_admitted<'a>(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    path: &Path,
    content: &str,
    config: impl Into<WriteConfig<'a>>,
    params: &serde_json::Value,
    created: bool,
    moved_from: &Path,
    after_syntax: &dyn Fn(),
) -> Result<WriteResult, AftError> {
    write_format_validate_impl(
        tool_policy,
        path,
        content,
        config.into(),
        params,
        true,
        None,
        created,
        None,
        Some(after_syntax),
        Expected::MovedFrom(moved_from),
    )
}

pub(crate) mod bash;

mod python_indent;

pub(crate) mod swift;

pub mod tool_launcher;

/// What the shared write pipeline must find at the path to write there.
#[derive(Clone, Copy)]
enum Expected<'a> {
    /// This version, which can also say that there is no file.
    Version(&'a mutation::Version),
    /// No file, because the content is moved here from this path.
    MovedFrom(&'a Path),
}

fn write_format_validate_impl(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    path: &Path,
    content: &str,
    config: WriteConfig<'_>,
    params: &serde_json::Value,
    defer_full_validation: bool,
    captured_original: Option<&str>,
    syntax_checked_by_caller: bool,
    file_locks: Option<Vec<mutation::FileLock>>,
    after_syntax: Option<&dyn Fn()>,
    expected: Expected<'_>,
) -> Result<WriteResult, AftError> {
    let language_path = config.language_link.unwrap_or(path);
    if let Expected::Version(seen) = expected {
        seen.check_without_reading(path)?;
        seen.require_text(path)?;
    }
    // A file this call creates has no prior content: it cannot be rolled back
    // to anything, so an invalid result is kept and reported through
    // `syntax_error_line` instead. With `syntax_checked_by_caller`, the file
    // was created earlier in the caller's own multi-step operation: it also
    // has no prior content to protect, and the caller checks its syntax.
    let existed = !matches!(expected, Expected::MovedFrom(_))
        && !syntax_checked_by_caller
        && (captured_original.is_some() || path.exists());
    let pre_write_content = if let Some(source) = captured_original {
        Some(std::borrow::Cow::Borrowed(source))
    } else if existed {
        #[cfg(test)]
        WRITE_PIPELINE_READS.with(|count| count.set(count.get() + 1));
        read_edit_text(path).ok().map(std::borrow::Cow::Owned)
    } else {
        None
    };
    // Existing clean files are protected from invalid mutations. New files have
    // no safe prior content to restore, so their pre-write validity remains None
    // and invalid syntax is reported without rollback.
    let mut was_syntax_valid = pre_write_content
        .as_deref()
        .and_then(|source| check_edited_source_syntax(language_path, source).valid);
    #[cfg(all(test, unix))]
    swift::rollback_diagnostics::record(
        path,
        "original tree-sitter (existed, read, valid)",
        (existed, pre_write_content.is_some(), was_syntax_valid),
    );

    let _view_intent = crate::write_intent::record_paths([path]);
    // Step 1: Write
    let write_phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Write);
    let content_bytes = content.as_bytes();
    let write = match expected {
        // Compared once more here: parsing the old text, syncing the new one
        // and asking about a settings file take time, in which an editor can
        // save the file.
        Expected::Version(seen) => guarded::replace_text_seen(path, content_bytes, seen),
        Expected::MovedFrom(source) => {
            atomic_create_source(path, content_bytes, source).map_err(ReplaceError::Failed)
        }
    };
    let mut write_warnings = write
        .map_err(|error| match error {
            ReplaceError::Changed(error) => error,
            ReplaceError::Failed(error) => AftError::InvalidRequest {
                message: format!("failed to write file: {error}"),
            },
        })?
        .warnings;
    drop(file_locks);
    crate::tool_progress::report();
    drop(write_phase);

    // Step 2: Format (before validate so we validate the formatted content)
    let format_phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Format);
    let written = format::WrittenFile {
        bytes: content.as_bytes(),
        lock_held: after_syntax.is_some(),
        language_link: config.language_link,
    };
    let format::FormatOutcome {
        formatted,
        skipped_reason: format_skipped_reason,
        text: formatted_text,
        warnings: format_warnings,
    } = if config.target_formatting {
        format::auto_format_write_target(tool_policy, path, config.session, written)
    } else {
        format::auto_format(tool_policy, path, config.session, written)
    };
    let expected_text = formatted_text.as_deref().unwrap_or(content);
    for warning in format_warnings {
        if !write_warnings.contains(&warning) {
            write_warnings.push(warning);
        }
    }
    let config = config.session;
    drop(format_phase);

    // Step 3: Validate syntax
    #[cfg(test)]
    if let Some(hook) = AFTER_FORMAT.with(|slot| slot.replace(None)) {
        hook();
    }
    #[cfg(test)]
    WRITE_PIPELINE_READS.with(|count| count.set(count.get() + 1));
    let mut final_text = ObservedFinalText::read(path);
    let mut syntax_error_line = None;
    let mut syntax_skipped_reason = None;
    let syntax_valid = final_text
        .as_ref()
        .map(|observed| observed.text.as_str())
        .filter(|_| !syntax_checked_by_caller)
        .and_then(|source| {
            if !existed {
                let check = check_created_file_syntax(tool_policy, language_path, source);
                syntax_error_line = check.first_error_line;
                syntax_skipped_reason = check.skipped_reason;
                return check.valid;
            }
            let check = check_final_edit_syntax_with_original(
                tool_policy,
                language_path,
                source,
                pre_write_content.as_deref(),
                &mut was_syntax_valid,
            );
            syntax_skipped_reason = check.skipped_reason;
            check.valid
        });
    #[cfg(all(test, unix))]
    swift::rollback_diagnostics::record(
        path,
        "original validity after confirmation",
        was_syntax_valid,
    );
    let mut rollback_skipped_reason = None;
    let rolled_back = if was_syntax_valid == Some(true) && syntax_valid == Some(false) {
        if let Some(original) = pre_write_content.as_ref() {
            #[cfg(any(test, feature = "test-support"))]
            {
                let hook = BEFORE_SYNTAX_ROLLBACK.with(|slot| slot.replace(None));
                if let Some(hook) = hook {
                    hook();
                }
            }
            let _rollback_admission = after_syntax
                .is_none()
                .then(|| mutation::lock_files(&[path]));
            // Taken before the comparison, so that a save after it is noticed too.
            let seen = mutation::Version::without_content(path);
            let current = ObservedFinalText::read(path);
            if !final_text
                .as_ref()
                .zip(current.as_ref())
                .is_some_and(|(observed, current)| {
                    observed.text == expected_text
                        && current.text == observed.text
                        && current.version == observed.version
                })
            {
                final_text = current;
                rollback_skipped_reason = Some("file_changed");
                false
            } else {
                let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Write);
                match guarded::replace_seen(path, original.as_bytes(), &seen) {
                    Ok(rollback) => {
                        for warning in rollback.warnings {
                            if !write_warnings.contains(&warning) {
                                write_warnings.push(warning);
                            }
                        }
                        true
                    }
                    Err(ReplaceError::Changed(_)) => {
                        final_text = ObservedFinalText::read(path);
                        rollback_skipped_reason = Some("file_changed");
                        false
                    }
                    Err(ReplaceError::Failed(error)) => {
                        return Err(AftError::InvalidRequest {
                            message: format!("failed to roll back invalid edit: {error}"),
                        });
                    }
                }
            }
        } else {
            false
        }
    } else {
        false
    };
    if let Some(after_syntax) = after_syntax {
        after_syntax();
    }

    // Step 4: Full validation (type checker) — only when requested
    // Explicit param overrides config. Valid values: "syntax" | "full" | "off".
    let validate_requested = full_validation_requested(config, params) && !defer_full_validation;
    let (validation_errors, validate_skipped_reason) = if validate_requested {
        notify_full_validation_start();
        let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Validate);
        format::validate_full(tool_policy, language_path, config)
    } else {
        (Vec::new(), None)
    };

    if validate_requested {
        // Checkers can modify files, including a just-rolled-back file. Observe
        // their post-state before sharing text with response and LSP consumers.
        #[cfg(test)]
        WRITE_PIPELINE_READS.with(|count| count.set(count.get() + 1));
        final_text = ObservedFinalText::read(path);
    } else if rolled_back {
        final_text = ObservedFinalText::read(path);
    }
    let overtaken = matches!(
        format_skipped_reason.as_deref(),
        Some("file_changed" | "file_deleted")
    );
    let reformatted_excerpt = if rolled_back || rollback_skipped_reason.is_some() || overtaken {
        None
    } else {
        final_text
            .as_ref()
            .and_then(|observed| compute_reformatted_excerpt(content, &observed.text))
    };

    crate::tool_progress::report();
    Ok(WriteResult {
        markdown_table_advisory: final_text
            .as_ref()
            .and_then(|observed| markdown_table_advisory(language_path, &observed.text)),
        syntax_valid,
        syntax_skipped_reason,
        syntax_error_line,
        formatted,
        format_skipped_reason,
        validate_requested,
        validation_errors,
        validate_skipped_reason,
        rolled_back,
        rollback_skipped_reason,
        lsp_outcome: None,
        reformatted_excerpt,
        formatted_text,
        final_text,
        write_warnings,
    })
}

#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct SyntaxVerdict {
    pub valid: Option<bool>,
    pub skipped_reason: Option<&'static str>,
}

/// Check final edit bytes without using the verdict to decide whether to roll back.
pub fn check_final_edit_syntax(
    tool_policy: &dyn tool_launcher::ToolLauncher,
    path: &Path,
    source: &str,
) -> SyntaxVerdict {
    check_final_edit_syntax_with_original(tool_policy, path, source, None, &mut None)
}

fn check_final_edit_syntax_with_original(
    tool_policy: &dyn tool_launcher::ToolLauncher,
    path: &Path,
    source: &str,
    original: Option<&str>,
    original_valid: &mut Option<bool>,
) -> SyntaxVerdict {
    let mut check = check_edited_source_syntax(path, source);
    #[cfg(all(test, unix))]
    swift::rollback_diagnostics::record(path, "edited tree-sitter validity", check.valid);
    check.valid = if bash::applies(path) {
        bash::confirm_if_needed(tool_policy, source, original, original_valid, check.valid)
    } else {
        swift::confirm_if_needed(
            tool_policy,
            path,
            source,
            original,
            original_valid,
            check.valid,
        )
    };
    check
}

impl SyntaxVerdict {
    fn from_parse_error(error: &AftError) -> Self {
        let skipped_reason = match error {
            AftError::GrammarUnavailable { .. } | AftError::GrammarParseTimeout { .. } => {
                Some(error.code())
            }
            _ => None,
        };
        Self {
            valid: None,
            skipped_reason,
        }
    }
}

#[doc(hidden)]
pub fn check_edited_source_syntax(path: &Path, source: &str) -> SyntaxVerdict {
    match parse_captured_syntax_with_lang(path, source) {
        Ok(Some((tree, lang))) => match tree_syntax_error_line(&tree, source, lang) {
            Ok(line) => SyntaxVerdict {
                valid: Some(line.is_none()),
                skipped_reason: None,
            },
            Err(reason) => SyntaxVerdict {
                valid: None,
                skipped_reason: Some(reason),
            },
        },
        Ok(None) => SyntaxVerdict::default(),
        Err(error) => SyntaxVerdict::from_parse_error(&error),
    }
}

#[cfg(test)]
fn parse_captured_syntax(path: &Path, source: &str) -> Option<tree_sitter::Tree> {
    parse_captured_syntax_with_lang(path, source)
        .ok()
        .flatten()
        .map(|(tree, _)| tree)
}

/// Parse an edit result for syntax checking, returning the language too so
/// language-specific checks (Python indentation) can run on the same tree.

fn parse_captured_syntax_with_lang(
    path: &Path,
    source: &str,
) -> Result<Option<(tree_sitter::Tree, LangId)>, AftError> {
    let Some(lang) = detect_language_any(path, true) else {
        return Ok(None);
    };
    // Markdown renderers recover from block-grammar errors. They do not make
    // the document invalid or justify undoing a prose edit.
    if lang == LangId::Markdown {
        return Ok(None);
    }
    #[cfg(any(test, feature = "test-support"))]
    A03_SYNTAX_PARSES.with(|count| count.set(count.get() + 1));
    let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Syntax);
    // The parser loads only verified local bytes, applies the downloaded
    // grammar's deadline, and rejects .v/.vh that are not confirmed as SystemVerilog.
    parse_source_with_cached_parser(path, source, lang).map(|tree| Some((tree, lang)))
}

/// Name the first table row containing an unescaped pipe inside a paired code
/// span. GitHub-flavored Markdown splits cells at these pipes even inside
/// backticks; ordinary cell delimiters and recoverable Markdown parser errors
/// are not defects by themselves.

#[doc(hidden)]
pub fn markdown_table_advisory(path: &Path, source: &str) -> Option<String> {
    if detect_language(path) != Some(LangId::Markdown) {
        return None;
    }
    let tree = parse_source_with_cached_parser(path, source, LangId::Markdown).ok()?;
    let lines: Vec<_> = source.lines().collect();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if matches!(node.kind(), "pipe_table_row" | "pipe_table_header") {
            let row = node.start_position().row;
            if lines
                .get(row)
                .is_some_and(|line| code_span_has_unescaped_pipe(line))
            {
                return Some(format!(
                    "Markdown table at line {}: an unescaped `|` inside a cell splits it",
                    row + 1,
                ));
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return None;
            }
        }
    }
}

fn code_span_has_unescaped_pipe(line: &str) -> bool {
    let bytes = line.as_bytes();
    let escaped = |index: usize| {
        bytes[..index]
            .iter()
            .rev()
            .take_while(|byte| **byte == b'\\')
            .count()
            % 2
            == 1
    };
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'`' || escaped(index) {
            index += 1;
            continue;
        }
        let open = index;
        while index < bytes.len() && bytes[index] == b'`' {
            index += 1;
        }
        let width = index - open;
        let content_start = index;
        let mut closed = false;
        let mut pipe = false;
        while index < bytes.len() {
            if bytes[index] == b'|' && !escaped(index) {
                pipe = true;
            }
            if bytes[index] == b'`' {
                let close = index;
                while index < bytes.len() && bytes[index] == b'`' {
                    index += 1;
                }
                if index - close == width {
                    if pipe {
                        return true;
                    }
                    closed = true;
                    break;
                }
            } else {
                index += 1;
            }
        }
        if !closed {
            index = content_start;
        }
    }
    false
}

/// Syntax verdict for a file the current call created.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub struct CreatedFileSyntax {
    /// `None` when no parser or compiler could give a definite verdict.
    pub valid: Option<bool>,
    pub skipped_reason: Option<&'static str>,
    /// 1-based line of the first parse error. Set only when `valid` is
    /// `Some(false)` after any compiler confirmation.
    pub first_error_line: Option<usize>,
}

/// Check the syntax of a file that did not exist before this call.
///
/// A new file cannot be rolled back to earlier content, so an invalid result
/// is kept on disk and reported to the agent instead. The error line comes
/// from the same tree-sitter parse that produced the verdict. Swift files that
/// tree-sitter rejects are confirmed with `swiftc -parse` first, and bash
/// files with `bash -n`, so a file the compiler or shell accepts counts as
/// valid and carries no error line. For a bash error the shell confirms, the
/// line bash names is preferred over tree-sitter's. An unavailable compiler or
/// shell verdict is unknown and carries a reason instead of an error line;
/// for bash that includes a missing shell, since tree-sitter-bash alone
/// rejects some valid scripts. C-family parser errors confined to conditional
/// preprocessor code also produce an unknown verdict.

#[doc(hidden)]
pub fn check_created_file_syntax(
    tool_policy: &dyn crate::edit::tool_launcher::ToolLauncher,
    path: &Path,
    source: &str,
) -> CreatedFileSyntax {
    let (tree, lang) = match parse_captured_syntax_with_lang(path, source) {
        Ok(Some(parsed)) => parsed,
        unparsed => {
            return CreatedFileSyntax {
                valid: None,
                skipped_reason: unparsed
                    .err()
                    .and_then(|error| SyntaxVerdict::from_parse_error(&error).skipped_reason),
                first_error_line: None,
            }
        }
    };
    // tree-sitter's verdict, including the Python indentation check, is
    // computed once; the bash and Swift confirmations below re-judge only a
    // rejection, exactly as they do for an existing file's edit.
    let error_line = match tree_syntax_error_line(&tree, source, lang) {
        Ok(line) => line,
        Err(reason) => {
            return CreatedFileSyntax {
                valid: None,
                skipped_reason: Some(reason),
                first_error_line: None,
            }
        }
    };
    let tree_valid = Some(error_line.is_none());
    // The line bash itself named for a syntax error it confirmed.
    let mut shell_error_line = None;
    let (valid, skipped_reason) = if tree_valid == Some(false) && bash::applies(path) {
        match bash::confirm_created(tool_policy, source) {
            Ok(bash::ShellVerdict::Valid) => (Some(true), None),
            Ok(bash::ShellVerdict::Broken(line)) => {
                shell_error_line = line;
                (Some(false), None)
            }
            Err(reason) => (None, Some(reason)),
        }
    } else {
        match swift::confirm_created(tool_policy, path, source, tree_valid) {
            Ok(valid) => (valid, None),
            Err(reason) => (None, Some(reason)),
        }
    };
    let first_error_line = if valid == Some(false) {
        shell_error_line.or(error_line)
    } else {
        None
    };
    CreatedFileSyntax {
        valid,
        skipped_reason,
        first_error_line,
    }
}

/// 1-based line of the first token the parser could not fit, in document
/// order: the first stray token inside an ERROR node, or a MISSING node.
///
/// Error recovery can wrap many valid statements in one ERROR node whose
/// start is a line with no mistake on it; the tokens the parser actually got
/// stuck on follow those complete statements. So inside an ERROR the walk
/// skips complete, error-free subtrees and comments, and reports the first
/// bare token, or descends into a nested error that comes first. Outside an
/// ERROR it follows the first child whose subtree carries an error
/// (tree-sitter's `has_error`). An ERROR with nothing else to point at is
/// reported at its own start. Returns `None` only for a tree without errors.
/// The walk is iterative so deeply nested trees cannot overflow the stack.

pub(crate) fn first_syntax_error_line(mut node: tree_sitter::Node<'_>) -> Option<usize> {
    let line = |node: tree_sitter::Node<'_>| node.start_position().row + 1;
    'descend: loop {
        if node.is_missing() {
            return Some(line(node));
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.has_error() || child.is_error() || child.is_missing() {
                node = child;
                continue 'descend;
            }
            if node.is_error() && !child.is_extra() && child.child_count() == 0 {
                return Some(line(child));
            }
        }
        return node.is_error().then(|| line(node));
    }
}

thread_local! {
    static FULL_VALIDATION_START_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Runs once after the formatter's result is installed and before the file
    /// is read back, where a save from an editor can land.
    #[cfg(test)]
    pub(crate) static AFTER_FORMAT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) static BEFORE_SYNTAX_ROLLBACK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests {
    #[test]
    fn markdown_parser_errors_are_not_edit_syntax_verdicts() {
        let source = "| a | b |\n|---|---|\n| x | x || y |\n";
        let path = Path::new("report.md");
        let tree = parse_source_with_cached_parser(path, source, LangId::Markdown).unwrap();
        assert!(
            tree.root_node().has_error(),
            "fixture must exercise a parser error"
        );
        assert_eq!(validate_syntax_str(source, path), None);
        assert_eq!(check_edited_source_syntax(path, source).valid, None);
        assert_eq!(markdown_table_advisory(path, source), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn swift_parser_accepts_tuple_metatype() {
        let Some(()) = swift::with_native_swiftc(|| {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("tuple.swift");
            let original = "let value = 1\n";
            let updated = "_ = (Int, Result<String, Error>).self\n";
            std::fs::write(&path, original).unwrap();
            assert_eq!(validate_syntax_str(updated, &path), Some(false));
            let config = Config {
                format_on_edit: false,
                ..Config::default()
            };
            let mut result = write_format_validate(
                &crate::edit::test_launcher::Unconfined,
                &path,
                updated,
                &config,
                &serde_json::json!({}),
            )
            .unwrap();
            assert!(!result.rolled_back);
            assert_eq!(result.syntax_valid, Some(true));
            assert_eq!(result.final_content(&path), Some(updated));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);
        }) else {
            eprintln!("skipping native Swift parser test: swiftc is unavailable");
            return;
        };
    }

    use super::*;

    const SPLIT_EXTERN: &str = include_str!("../tests/fixtures/split-extern.h");

    fn assert_conditional_syntax_is_unchecked(path: &str) {
        let path = Path::new(path);
        let tree = parse_captured_syntax(path, SPLIT_EXTERN).unwrap();
        assert!(
            tree.root_node().has_error(),
            "fixture must exercise a parser error"
        );
        let check = check_edited_source_syntax(path, SPLIT_EXTERN);
        assert_eq!(
            check.valid,
            None,
            "{}: {}",
            path.display(),
            tree.root_node().to_sexp()
        );
        assert!(check.skipped_reason.is_some());
    }

    #[test]
    fn c_conditional_syntax_is_unchecked() {
        assert_conditional_syntax_is_unchecked("sample.h");
    }

    #[test]
    fn cpp_conditional_syntax_is_unchecked() {
        assert_conditional_syntax_is_unchecked("sample.hpp");
    }

    #[test]
    fn objc_conditional_syntax_is_unchecked() {
        assert_conditional_syntax_is_unchecked("sample.m");
    }

    #[test]
    fn conditional_syntax_keeps_errors_in_unconditional_code() {
        for path in [Path::new("sample.h"), Path::new("sample.hpp")] {
            for (source, error_line) in [
                (format!("{SPLIT_EXTERN}int broken = ;\n"), 10),
                (
                    SPLIT_EXTERN.replace("int answer(void);", "int broken = ;"),
                    5,
                ),
                (
                    "/*\n#ifdef MAYBE\n*/\nint broken = ;\n/*\n#endif\n*/\n".to_owned(),
                    4,
                ),
                (
                    "#if FLAG\nint answer(void);\n#endif\nint missing\n".to_owned(),
                    4,
                ),
            ] {
                let check = check_created_file_syntax(&test_launcher::Unconfined, path, &source);
                assert_eq!(check.valid, Some(false), "{}:\n{source}", path.display());
                assert_eq!(
                    check.first_error_line,
                    Some(error_line),
                    "{}:\n{source}",
                    path.display()
                );
                assert_eq!(check.skipped_reason, None);
            }
        }
    }

    #[test]
    fn conditional_syntax_only_skips_trees_with_errors() {
        let path = Path::new("sample.c");
        let valid = "#ifndef FLAG\nint a;\n#elif FLAG == 2\nint b;\n#else\nint c;\n#endif\n";
        assert_eq!(check_edited_source_syntax(path, valid).valid, Some(true));
        for declaration in ["int a;", "int b;", "int c;"] {
            let source = valid.replace(declaration, "int bad = ;");
            let check = check_edited_source_syntax(path, &source);
            assert_eq!(check.valid, None, "{source}");
            assert_eq!(
                check.skipped_reason,
                Some("preprocessor_conditional"),
                "{source}"
            );
        }
    }

    /// A valid script whose escaped `[ ... \< ... ]` comparison tree-sitter-bash
    /// cannot parse. Error recovery wraps lines 6-69 in one ERROR that starts
    /// at `set -u`; inside it, the complete statements of lines 6-18 are
    /// followed by the bare `while` and `[` tokens of line 19, where the parse
    /// got stuck.
    const BASH_GRAMMAR_GAP_FIXTURE: &str = include_str!("../tests/fixtures/aft-window-6deceda4.sh");

    #[test]
    fn syntax_error_line_points_at_stuck_token_not_recovery_wrapper() {
        let path = Path::new("new.sh");
        let tree = parse_captured_syntax(path, BASH_GRAMMAR_GAP_FIXTURE).unwrap();
        let mut cursor = tree.root_node().walk();
        let outer = tree
            .root_node()
            .children(&mut cursor)
            .find(|child| child.is_error())
            .unwrap();
        assert_eq!(outer.start_position().row + 1, 6);
        assert_eq!(first_syntax_error_line(tree.root_node()), Some(19));

        // Truly broken: the recovery ERROR starts at `in` on line 3 and holds
        // the valid `a)` item before the stray `b` on line 5, the line
        // `bash -n` reports.
        let broken_case = "set -u\necho a\ncase x in\n  a) echo ;;\n  b echo ;;\nesac\n";
        let tree = parse_captured_syntax(path, broken_case).unwrap();
        assert_eq!(first_syntax_error_line(tree.root_node()), Some(5));

        let broken = "#!/usr/bin/env bash\nset -u\nif true; then\n  )\nfi\n";
        let tree = parse_captured_syntax(path, broken).unwrap();
        assert_eq!(first_syntax_error_line(tree.root_node()), Some(4));
        let clean = parse_captured_syntax(path, "set -u\necho ok\n").unwrap();
        assert_eq!(first_syntax_error_line(clean.root_node()), None);
    }

    /// The bisected trigger: an escaped `\<` (or `\>`) string comparison inside
    /// `[ ... ]`. The other suspects in the fixture parse cleanly on their own.
    #[test]
    fn bash_syntax_grammar_gap_is_escaped_comparison() {
        let path = Path::new("new.sh");
        for source in [
            "[ a \\< b ]\n",
            "[ a \\> b ]\n",
            "while [ a \\< b ]; do :; done\n",
        ] {
            let tree = parse_captured_syntax(path, source).unwrap();
            assert!(
                tree.root_node().has_error(),
                "{}",
                tree.root_node().to_sexp()
            );
        }
        let fixture_lines: Vec<&str> = BASH_GRAMMAR_GAP_FIXTURE.lines().collect();
        for source in [
            // `aft_pid()`: `python3 -c` with a single-quoted program after a
            // `\` line continuation (fixture lines 14-17).
            fixture_lines[13..17].join("\n"),
            // `awk 'NR==2{...}'` inside `$(...)` (fixture line 20).
            fixture_lines[19].to_string(),
            "while [ a = b ]; do :; done\n".to_string(),
        ] {
            let tree = parse_captured_syntax(path, &source).unwrap();
            assert!(
                !tree.root_node().has_error(),
                "{}",
                tree.root_node().to_sexp()
            );
        }
    }

    #[test]
    fn created_file_syntax_reports_first_error_line() {
        let path = Path::new("new.ts");
        // ERROR node on line 3 (later lines are broken too).
        let check = check_created_file_syntax(
            &crate::edit::test_launcher::Unconfined,
            path,
            "const a = 1;\nconst b = 2;\nfunction broken( {{\nconst c = ;\n",
        );
        assert_eq!(check.valid, Some(false));
        assert_eq!(check.first_error_line, Some(3));
        // A MISSING node (unclosed call) also counts.
        let missing = check_created_file_syntax(
            &crate::edit::test_launcher::Unconfined,
            path,
            "const a = 1;\nfoo(1\n",
        );
        assert_eq!(missing.valid, Some(false));
        assert!(missing.first_error_line.is_some_and(|line| line >= 2));
        let valid = check_created_file_syntax(
            &crate::edit::test_launcher::Unconfined,
            path,
            "const a = 1;\n",
        );
        assert_eq!(valid.valid, Some(true));
        assert_eq!(valid.first_error_line, None);
        let unsupported = check_created_file_syntax(
            &crate::edit::test_launcher::Unconfined,
            Path::new("notes.unknownext"),
            "{{",
        );
        assert_eq!(unsupported.valid, None);
        assert_eq!(unsupported.first_error_line, None);
    }

    /// A Python file tree-sitter accepts but CPython rejects for its block
    /// indentation is judged invalid on the same path as bash and Swift files,
    /// with the line of the misplaced statement. Neither the bash nor the
    /// Swift confirmation re-judges a Python verdict.
    #[test]
    fn created_python_file_reports_indentation_error_line() {
        let path = Path::new("new.py");
        let broken = "def g():\n    if True:\n        return 2\n            y = 5\n    return 3\n";
        let policy = crate::edit::test_launcher::Unconfined;
        let check = check_created_file_syntax(&policy, path, broken);
        assert_eq!(check.valid, Some(false));
        assert_eq!(check.skipped_reason, None);
        assert_eq!(check.first_error_line, Some(4));
        assert_eq!(validate_syntax_str(broken, path), Some(false));
        let valid = "def g():\n    if True:\n        return 2\n    return 3\n";
        assert_eq!(
            check_created_file_syntax(&policy, path, valid).valid,
            Some(true)
        );
    }

    #[test]
    fn created_file_pipeline_keeps_invalid_new_file_and_reports_line() {
        let temp = tempfile::tempdir().unwrap();
        let config = Config {
            format_on_edit: false,
            ..Config::default()
        };
        let path = temp.path().join("new.ts");
        let broken = "const a = 1;\n\nfunction {\n";
        let result = write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            broken,
            &config,
            &serde_json::json!({}),
        )
        .unwrap();
        assert!(!result.rolled_back);
        assert_eq!(result.syntax_valid, Some(false));
        assert_eq!(result.syntax_error_line, Some(3));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);

        // The same content written over an existing clean file rolls back and
        // carries no created-file line.
        let existing = temp.path().join("existing.ts");
        std::fs::write(&existing, "const a = 1;\n").unwrap();
        let result = write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &existing,
            broken,
            &config,
            &serde_json::json!({}),
        )
        .unwrap();
        assert!(result.rolled_back);
        assert_eq!(result.syntax_error_line, None);
    }
    /// A line diff that runs out of time still describes the edit exactly:
    /// replaying its changes rebuilds both texts, and its counts agree with
    /// the line totals. It is only coarser than the untimed diff.
    #[test]
    fn timed_out_diff_is_coarser_but_still_correct() {
        let before = (0..4_000)
            .map(|i| format!("line {i}\n"))
            .collect::<String>();
        let after = (0..4_000)
            .map(|i| {
                if i % 3 == 0 {
                    format!("changed {i}\n")
                } else {
                    format!("line {i}\n")
                }
            })
            .collect::<String>();
        let untimed = similar::TextDiff::from_lines(&before, &after);
        let timed_out = construct_diff_with_timeout(&before, &after, std::time::Duration::ZERO);
        fn changed<'a>(diff: &similar::TextDiff<'a, 'a, 'a, str>) -> usize {
            diff.iter_all_changes()
                .filter(|change| change.tag() != similar::ChangeTag::Equal)
                .count()
        }
        assert!(
            changed(&timed_out) > changed(&untimed),
            "a zero timeout did not coarsen the diff, so the deadline was not applied"
        );
        let mut rebuilt_before = String::new();
        let mut rebuilt_after = String::new();
        for change in timed_out.iter_all_changes() {
            match change.tag() {
                similar::ChangeTag::Equal => {
                    rebuilt_before.push_str(change.value());
                    rebuilt_after.push_str(change.value());
                }
                similar::ChangeTag::Delete => rebuilt_before.push_str(change.value()),
                similar::ChangeTag::Insert => rebuilt_after.push_str(change.value()),
            }
        }
        assert_eq!(rebuilt_before, before);
        assert_eq!(rebuilt_after, after);
        let (additions, deletions) = counts_from_diff(&timed_out);
        assert_eq!(additions, deletions, "both texts have 4,000 lines");
        assert!(timed_out
            .unified_diff()
            .header("a.txt", "a.txt")
            .to_string()
            .contains("+changed 0\n"));
    }
    #[test]
    fn a03_diff_construction_bound_and_output_goldens() {
        // The goldens are the untimed diff; keep the time limit out of reach
        // so a loaded machine cannot make this test compare a coarser diff.
        DIFF_TIMEOUT_OVERRIDE
            .with(|timeout| timeout.set(Some(std::time::Duration::from_secs(3600))));
        let cases = [
            (String::new(), "é\r\n".to_owned()),
            ("same\n".to_owned(), "same\n".to_owned()),
            ("one\r\ntwo".to_owned(), "one\r\n三\n".to_owned()),
            (
                (0..2_000).map(|i| format!("before-{i:05}\n")).collect(),
                (0..2_000).map(|i| format!("after--{i:05}\n")).collect(),
            ),
            (
                (0..2_000).map(|i| format!("{i:05}\n")).collect(),
                (0..2_000).rev().map(|i| format!("{i:05}\n")).collect(),
            ),
            ("a\n".repeat(300_000), "a\n".repeat(300_000) + "new\n"),
        ];
        for (before, after) in cases {
            let baseline = similar::TextDiff::from_lines(&before, &after);
            let patch = if before == after {
                "Index: golden.ts\n===================================================================\n--- golden.ts\n+++ golden.ts\n".to_owned()
            } else {
                format!("Index: golden.ts\n===================================================================\n{}", baseline.unified_diff().header("golden.ts", "golden.ts"))
            };
            let additions = baseline
                .iter_all_changes()
                .filter(|c| c.tag() == similar::ChangeTag::Insert)
                .count();
            let deletions = baseline
                .iter_all_changes()
                .filter(|c| c.tag() == similar::ChangeTag::Delete)
                .count();
            for full in [false, true] {
                A03_DIFF_CONSTRUCTIONS.with(|counter| counter.set(0));
                let params = serde_json::json!({"include_diff_content": full});
                let mut actual = serde_json::json!({});
                attach_preview_diff(&mut actual, &params, "golden.ts", &before, &after);
                let info = if !full {
                    serde_json::json!({"additions": additions, "deletions": deletions})
                } else if before.len() > 512 * 1024 || after.len() > 512 * 1024 {
                    serde_json::json!({"additions": additions, "deletions": deletions, "truncated": true})
                } else {
                    serde_json::json!({"additions": additions, "deletions": deletions, "before": before, "after": after})
                };
                assert_eq!(
                    actual,
                    serde_json::json!({"metadata": {"diff": patch}, "preview": true, "diff": info, "preview_diff": patch})
                );
                let constructions = A03_DIFF_CONSTRUCTIONS.with(|counter| counter.get());
                eprintln!(
                    "A03 preview diff bytes={}/{}: constructions={constructions}",
                    before.len(),
                    after.len()
                );
                assert_eq!(
                    constructions, 1,
                    "one construction per preview before/after pair"
                );
                A03_DIFF_CONSTRUCTIONS.with(|counter| counter.set(0));
                let mut applied = serde_json::json!({});
                let apply_params =
                    serde_json::json!({"include_diff": true, "include_diff_content": full});
                attach_edit_diff(&mut applied, &apply_params, "golden.ts", &before, &after);
                assert_eq!(
                    applied,
                    serde_json::json!({"metadata": {"diff": patch}, "diff": info})
                );
                assert_eq!(
                    A03_DIFF_CONSTRUCTIONS.with(|counter| counter.get()),
                    1,
                    "one construction per apply pair"
                );
            }
        }
        DIFF_TIMEOUT_OVERRIDE.with(|timeout| timeout.set(None));
    }

    #[test]
    fn a03_buffer_identity_rollback_and_encoding_refusal() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("edge.ts");
        std::fs::write(&path, "const value = 1;\n").unwrap();
        let (source, observation) = read_edit_source(&path).unwrap();
        let mut result = write_format_validate_observed(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "function {",
            &Config::default(),
            &serde_json::json!({}),
            &source,
            &observation,
        )
        .unwrap();
        assert!(result.rolled_back);
        assert_eq!(result.syntax_valid, Some(false));
        assert_eq!(result.final_content(&path), Some("const value = 1;\n"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        std::fs::write(&path, "const external = 8;\n").unwrap();
        assert_eq!(result.final_content(&path), Some("const external = 8;\n"));
        // A stale valid source must not cause rollback against a now-invalid file.
        std::fs::write(&path, "function { external-invalid").unwrap();
        let error = write_format_validate_observed(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "function { new-invalid",
            &Config::default(),
            &serde_json::json!({}),
            &source,
            &observation,
        )
        .err()
        .expect("stale edit must be refused");
        assert_eq!(error.code(), "file_changed_since_read");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "function { external-invalid"
        );
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        let before = blake3::hash(&std::fs::read(&path).unwrap());
        let error = read_edit_source(&path)
            .err()
            .expect("UTF-16 must be refused");
        assert_eq!(
            text_target::refusal(&error).unwrap().to_error_json()["kind"],
            "UTF-16"
        );
        let error = write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "const value = 2;\n",
            &Config::default(),
            &serde_json::json!({}),
        )
        .err()
        .expect("the shared writer must also refuse UTF-16");
        assert_eq!(error.code(), "not_a_text_file");
        assert_eq!(blake3::hash(&std::fs::read(&path).unwrap()), before);
    }

    // --- line_col_to_byte ---

    #[test]
    fn line_col_to_byte_empty_string() {
        assert_eq!(line_col_to_byte("", 0, 0), 0);
    }

    #[test]
    fn write_pipeline_reads_each_syntax_buffer_once() {
        let files = tempfile::tempdir().unwrap();
        let path = files.path().join("large.ts");
        let original = "const value = 1;\n".repeat(20_000);
        std::fs::write(&path, &original).unwrap();
        let updated = "const value = 2;\n".repeat(20_000);
        let config = Config {
            format_on_edit: false,
            ..Config::default()
        };
        WRITE_PIPELINE_READS.with(|count| count.set(0));
        crate::parser::work_counters::TREE_SOURCE_READS.with(|count| count.set(0));
        let result = write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            &updated,
            &config,
            &serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(result.syntax_valid, Some(true));
        assert!(!result.rolled_back);
        assert!(result.reformatted_excerpt.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);
        let reads = WRITE_PIPELINE_READS.with(|count| count.get())
            + crate::parser::work_counters::TREE_SOURCE_READS.with(|count| count.get());
        assert_eq!(reads, 2, "shared write pipeline content reads");
        let invalid = write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "function {",
            &config,
            &serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(invalid.syntax_valid, Some(false));
        assert!(invalid.rolled_back);
        assert!(invalid.reformatted_excerpt.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);
    }

    #[test]
    fn swift_write_pipeline_accepts_try_cast_with_dictionary_default() {
        let files = tempfile::tempdir().unwrap();
        let path = files.path().join("Transcript.swift");
        std::fs::write(
            &path,
            "import Foundation\nfunc decode(data: Data) throws {\n\
             let page = AgentTranscriptDecoder.decode(data)\n_ = page\n}\n",
        )
        .unwrap();
        let updated = "import Foundation
func decode(data: Data) throws {
    let json = try JSONSerialization.jsonObject(with: data) as? [String: Any] ?? [:]
    let page = AgentTranscriptDecoder.decode(json)
    _ = page
}
";
        let config = Config {
            format_on_edit: false,
            ..Config::default()
        };

        let result = write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            updated,
            &config,
            &serde_json::json!({}),
        )
        .unwrap();

        assert_eq!(result.syntax_valid, Some(true));
        assert!(!result.rolled_back);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);
    }

    #[test]
    fn swift_write_pipeline_accepts_try_await_optional_binding() {
        let files = tempfile::tempdir().unwrap();
        let path = files.path().join("ViewModel.swift");
        std::fs::write(&path, "class ViewModel {\n}\n").unwrap();
        let updated = "class ViewModel {
    func probe() async {
        if let fresh = try? await fleet.fetch() {
            rows = fresh.rows
        }
    }
}
";
        let config = Config {
            format_on_edit: false,
            ..Config::default()
        };

        let result = write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            updated,
            &config,
            &serde_json::json!({}),
        )
        .unwrap();

        assert_eq!(result.syntax_valid, Some(true));
        assert!(!result.rolled_back);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), updated);
    }

    #[test]
    fn line_col_to_byte_single_line() {
        let source = "hello";
        assert_eq!(line_col_to_byte(source, 0, 0), 0);
        assert_eq!(line_col_to_byte(source, 0, 3), 3);
        assert_eq!(line_col_to_byte(source, 0, 5), 5); // end of line
    }

    #[test]
    fn line_col_to_byte_multi_line() {
        let source = "abc\ndef\nghi\n";
        // line 0: "abc" at bytes 0..3, newline at 3
        assert_eq!(line_col_to_byte(source, 0, 0), 0);
        assert_eq!(line_col_to_byte(source, 0, 2), 2);
        // line 1: "def" at bytes 4..7, newline at 7
        assert_eq!(line_col_to_byte(source, 1, 0), 4);
        assert_eq!(line_col_to_byte(source, 1, 3), 7);
        // line 2: "ghi" at bytes 8..11, newline at 11
        assert_eq!(line_col_to_byte(source, 2, 0), 8);
        assert_eq!(line_col_to_byte(source, 2, 2), 10);
    }

    #[test]
    fn line_col_to_byte_last_line_no_trailing_newline() {
        let source = "abc\ndef";
        // line 1: "def" at bytes 4..7, no trailing newline
        assert_eq!(line_col_to_byte(source, 1, 0), 4);
        assert_eq!(line_col_to_byte(source, 1, 3), 7); // end
    }

    #[test]
    fn line_col_to_byte_multi_byte_utf8() {
        // "é" is 2 bytes in UTF-8
        let source = "café\nbar";
        // line 0: "café" is 5 bytes (c=1, a=1, f=1, é=2)
        assert_eq!(line_col_to_byte(source, 0, 0), 0);
        assert_eq!(line_col_to_byte(source, 0, 5), 5); // end of "café"
                                                       // line 1: "bar" starts at byte 6
        assert_eq!(line_col_to_byte(source, 1, 0), 6);
        assert_eq!(line_col_to_byte(source, 1, 2), 8);
    }

    #[test]
    fn line_col_to_byte_beyond_end() {
        let source = "abc";
        // Line beyond file returns source.len()
        assert_eq!(line_col_to_byte(source, 5, 0), source.len());
    }

    #[test]
    fn line_col_to_byte_col_clamped_to_line_length() {
        let source = "ab\ncd";
        // col=10 on a 2-char line should clamp to 2
        assert_eq!(line_col_to_byte(source, 0, 10), 2);
    }

    #[test]
    fn line_col_to_byte_treats_bare_cr_as_content() {
        let source = "alpha\rbeta\ngamma\n";
        let offsets = [
            line_col_to_byte(source, 0, 0),
            line_col_to_byte(source, 1, 0),
            line_col_to_byte(source, 2, 0),
        ];
        assert_eq!(offsets, [0, 11, 17]);
    }

    #[test]
    fn line_col_to_byte_crlf() {
        let source = "abc\r\ndef\r\nghi\r\n";
        assert_eq!(line_col_to_byte(source, 0, 0), 0);
        assert_eq!(line_col_to_byte(source, 0, 10), 3);
        assert_eq!(line_col_to_byte(source, 1, 0), 5);
        assert_eq!(line_col_to_byte(source, 1, 3), 8);
        assert_eq!(line_col_to_byte(source, 2, 0), 10);
    }

    // --- replace_byte_range ---

    #[test]
    fn replace_byte_range_basic() {
        let source = "hello world";
        let result = replace_byte_range(source, 6, 11, "rust").unwrap();
        assert_eq!(result, "hello rust");
    }

    #[test]
    fn replace_byte_range_delete() {
        let source = "hello world";
        let result = replace_byte_range(source, 5, 11, "").unwrap();
        assert_eq!(result, "hello");
    }

    #[test]
    fn replace_byte_range_insert_at_same_position() {
        let source = "helloworld";
        let result = replace_byte_range(source, 5, 5, " ").unwrap();
        assert_eq!(result, "hello world");
    }

    #[test]
    fn replace_byte_range_replace_entire_string() {
        let source = "old content";
        let result = replace_byte_range(source, 0, source.len(), "new content").unwrap();
        assert_eq!(result, "new content");
    }

    #[test]
    fn compute_reformatted_excerpt_self_suppresses_when_unchanged() {
        let s = "fn main() {\n    let x = 1;\n}\n";
        assert!(compute_reformatted_excerpt(s, s).is_none());
    }

    #[test]
    fn compute_reformatted_excerpt_includes_post_format_text() {
        let before = "fn  main( ){  let   x=1;  }";
        let after = "fn main() {\n    let x = 1;\n}\n";
        let excerpt = compute_reformatted_excerpt(before, after).expect("should diff");
        assert!(!excerpt.extensive);
        assert!(excerpt.text.contains("fn main()"));
        assert!(excerpt.text.contains("let x = 1"));
    }

    #[test]
    fn compute_reformatted_excerpt_extensive_when_over_line_cap() {
        let before: String = (0..80).map(|i| format!("line{i} ugly\n")).collect();
        let after: String = (0..80).map(|i| format!("line{i} neat\n")).collect();
        let excerpt = compute_reformatted_excerpt(&before, &after).expect("should diff");
        assert!(excerpt.extensive);
        assert!(excerpt.text.is_empty());
    }

    // --- validate_syntax_str: `&raw` must not be a false syntax error ---
    /// `&raw` where `raw` is an ordinary variable is valid Rust (a reference to
    /// the binding `raw`). `raw` is only a contextual keyword in the raw-borrow
    /// operators `&raw const` / `&raw mut`. tree-sitter-rust before 0.24.2
    /// mis-parsed a bare `&raw` as the start of a raw-borrow and emitted an
    /// ERROR node, so `validate_syntax_str` returned `Some(false)` and the edit
    /// pipeline rolled back a correct edit. This pins the fixed grammar
    /// behavior: a grammar downgrade that reintroduces the false positive fails
    /// here instead of silently discarding users' edits.
    #[test]
    fn validate_syntax_str_accepts_reference_to_variable_named_raw() {
        let path = Path::new("lib.rs");
        let src = "fn handle_hash(x: &u32) -> u32 { *x }\n\
                   fn main() {\n    let raw = 5u32;\n    let _ = handle_hash(&raw);\n}\n";
        assert_eq!(validate_syntax_str(src, path), Some(true));
    }

    /// The genuine raw-borrow operators must still parse cleanly (guard against
    /// a "fix" that loosens the grammar the wrong way).
    #[test]
    fn validate_syntax_str_accepts_raw_borrow_operators() {
        let path = Path::new("lib.rs");
        let const_borrow = "fn main() {\n    let x = 5u32;\n    let _p = &raw const x;\n}\n";
        let mut_borrow = "fn main() {\n    let mut x = 5u32;\n    let _p = &raw mut x;\n}\n";
        assert_eq!(validate_syntax_str(const_borrow, path), Some(true));
        assert_eq!(validate_syntax_str(mut_borrow, path), Some(true));
    }
}

#[cfg(test)]
mod audit11_regressions {
    use super::*;

    #[test]
    fn excerpt_caps_bound_owned_line_construction() {
        EXCERPT_COPIED_LINES.with(|count| count.set(0));
        let before = "old\n".repeat(80);
        let after = "new\n".repeat(80);
        let excerpt = compute_reformatted_excerpt(&before, &after).unwrap();
        assert!(excerpt.extensive);
        assert!(excerpt.text.is_empty());
        assert!(EXCERPT_COPIED_LINES.with(|count| count.get()) <= REFORMATTED_EXCERPT_MAX_LINES);
    }

    #[test]
    fn atomic_source_write_failure_preserves_every_original_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        let original = b"\xef\xbb\xbfexisting\r\n\xfflast";
        std::fs::write(&path, original).unwrap();
        let result = atomic_write_source_with(&path, b"new\r\n", None, |file, _| {
            use std::io::Write;
            file.write_all(b"partial")?;
            Err(std::io::Error::other("injected write failure"))
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn atomic_source_create_preserves_destination_that_appears_during_staging() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        let source = tempfile::NamedTempFile::new().unwrap();
        let error = atomic_write_source_to(
            &path,
            b"new",
            None,
            SourceWriteTarget::CreateNew {
                moved_from: source.path(),
            },
            |file, bytes| {
                use std::io::Write;
                file.write_all(bytes)?;
                std::fs::write(&path, b"independent work")
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"independent work");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn syntax_validation_reuses_one_loaded_grammar() {
        crate::parser::work_counters::GRAMMAR_LOADS.with(|count| count.set(0));
        assert_eq!(
            validate_syntax_str("let x = 1;", Path::new("a.ts")),
            Some(true)
        );
        assert_eq!(
            validate_syntax_str("function {", Path::new("a.ts")),
            Some(false)
        );
        assert_eq!(crate::parser::work_counters::grammar_loads(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn edit_and_syntax_rollback_replace_instead_of_truncating() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ts");
        let original = b"\xef\xbb\xbflet x = 1;\r\n";
        std::fs::write(&path, original).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o751)).unwrap();
        let held_original = std::fs::File::open(&path).unwrap();
        let inode = held_original.metadata().unwrap().ino();
        let config = Config {
            format_on_edit: false,
            ..Default::default()
        };
        let updated = "\u{feff}let x = 2;\r\n";
        let result = write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            updated,
            &config,
            &serde_json::json!({}),
        )
        .unwrap();
        assert!(!result.rolled_back);
        assert_eq!(std::fs::read(&path).unwrap(), updated.as_bytes());
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o751
        );
        let held_updated = std::fs::File::open(&path).unwrap();
        let inode = held_updated.metadata().unwrap().ino();
        let result = write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "function {",
            &config,
            &serde_json::json!({}),
        )
        .unwrap();
        assert!(result.rolled_back);
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(std::fs::read(&path).unwrap(), updated.as_bytes());
    }
}

/// Source writes must never change who can read or reach a file: ACLs,
/// extended attributes, hard links, owner and group survive every edit.

#[cfg(all(test, unix))]
mod source_write_access_tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn plain_config() -> Config {
        Config {
            format_on_edit: false,
            ..Default::default()
        }
    }

    /// A POSIX ACL in the kernel's extended-attribute encoding: owner rw-,
    /// one named user r--, owning group ---, mask r--, other ---.
    #[cfg(target_os = "linux")]
    fn restrictive_acl(named_user: u32) -> Vec<u8> {
        const UNDEFINED_ID: u32 = u32::MAX;
        let mut blob = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (0x01u16, 6u16, UNDEFINED_ID),
            (0x02, 4, named_user),
            (0x04, 0, UNDEFINED_ID),
            (0x10, 4, UNDEFINED_ID),
            (0x20, 0, UNDEFINED_ID),
        ] {
            blob.extend_from_slice(&tag.to_le_bytes());
            blob.extend_from_slice(&perm.to_le_bytes());
            blob.extend_from_slice(&id.to_le_bytes());
        }
        blob
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn edit_keeps_posix_acl_and_does_not_widen_group_access() {
        use std::ffi::CString;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let name = CString::new("system.posix_acl_access").unwrap();
        let c_path = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated strings and a live byte slice.
        let blob = restrictive_acl(unsafe { libc::geteuid() } + 1);
        let set = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                name.as_ptr(),
                blob.as_ptr().cast(),
                blob.len(),
                0,
            )
        };
        assert_eq!(
            set,
            0,
            "the test file system must support POSIX ACLs: {}",
            std::io::Error::last_os_error()
        );
        let acl_of = |path: &Path| {
            let file = std::fs::File::open(path).unwrap();
            source_replacement::xattrs::snapshot(&file)
                .unwrap()
                .get(name.as_c_str())
                .cloned()
        };
        let before = acl_of(&path).expect("ACL stored");

        write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "new\n",
            &plain_config(),
            &serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        assert_eq!(acl_of(&path).as_ref(), Some(&before));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );

        // The copied ACL lets the atomic replacement proceed.
        let inode = std::fs::metadata(&path).unwrap().ino();
        assert_eq!(
            atomic_write_source(&path, b"third\n").unwrap().mode,
            SourceWriteMode::Replaced
        );
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(acl_of(&path).as_ref(), Some(&before));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn edit_keeps_macos_acl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");
        std::fs::write(&path, "old\n").unwrap();
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "user:nobody deny read"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        // Compare each entry's tag, UUID, kind and permissions. The names in
        // `ls -le` and `acl_to_text` come from a directory-service lookup that
        // can briefly print a UUID instead, which is not an ACL change.
        let acl_of = |path: &Path| -> Vec<String> {
            let text =
                source_replacement::xattrs::extended_acl_text(&std::fs::File::open(path).unwrap())
                    .unwrap()
                    .unwrap_or_default();
            text.lines()
                .skip(1)
                .map(|entry| {
                    let fields: Vec<&str> = entry.split(':').collect();
                    [0, 1, 4, 5]
                        .iter()
                        .filter_map(|index| fields.get(*index).copied())
                        .collect::<Vec<_>>()
                        .join(":")
                })
                .collect()
        };
        let before = acl_of(&path);
        assert!(
            before
                .iter()
                .any(|entry| entry.starts_with("user:") && entry.ends_with(":deny:read")),
            "{before:?}"
        );
        write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "new\n",
            &plain_config(),
            &serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        assert_eq!(acl_of(&path), before);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn edit_does_not_add_an_acl_inherited_from_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("inheriting");
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("plain.txt");
        // Created before the directory gains an inheritable entry, so the
        // original has no ACL of its own.
        std::fs::write(&path, "old\n").unwrap();
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "group:everyone allow read,file_inherit"])
            .arg(&folder)
            .status()
            .unwrap();
        assert!(status.success());
        let acl_of = |path: &Path| {
            source_replacement::xattrs::extended_acl_text(&std::fs::File::open(path).unwrap())
                .unwrap()
        };
        let probe = folder.join("probe.txt");
        std::fs::write(&probe, "").unwrap();
        assert!(
            acl_of(&probe).is_some(),
            "a new file in the folder must inherit an ACL for this test to mean anything"
        );
        assert_eq!(acl_of(&path), None);

        write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "new\n",
            &plain_config(),
            &serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        assert_eq!(acl_of(&path), None);
        let mode = atomic_write_source(&path, b"third\n").unwrap().mode;
        eprintln!("inherited-ACL directory write took {mode:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"third\n");
        assert_eq!(acl_of(&path), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn edit_does_not_add_an_acl_inherited_from_the_default_acl() {
        use std::ffi::CString;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("inheriting");
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("plain.txt");
        // Created before the directory gains a default ACL, so the original
        // has no access ACL of its own.
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        // Default ACL u::rwx, u:<other>:r, g::rwx, m::rwx, o::r. The named
        // entry makes new files store a real access ACL instead of folding
        // a minimal one into their mode bits.
        const UNDEFINED_ID: u32 = u32::MAX;
        // SAFETY: geteuid has no preconditions.
        let other_user = unsafe { libc::geteuid() } + 1;
        let mut blob = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (0x01u16, 7u16, UNDEFINED_ID),
            (0x02, 4, other_user),
            (0x04, 7, UNDEFINED_ID),
            (0x10, 7, UNDEFINED_ID),
            (0x20, 4, UNDEFINED_ID),
        ] {
            blob.extend_from_slice(&tag.to_le_bytes());
            blob.extend_from_slice(&perm.to_le_bytes());
            blob.extend_from_slice(&id.to_le_bytes());
        }
        let default_name = CString::new("system.posix_acl_default").unwrap();
        let c_folder = CString::new(folder.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated strings and a live byte slice.
        let set = unsafe {
            libc::setxattr(
                c_folder.as_ptr(),
                default_name.as_ptr(),
                blob.as_ptr().cast(),
                blob.len(),
                0,
            )
        };
        assert_eq!(
            set,
            0,
            "the test file system must support default ACLs: {}",
            std::io::Error::last_os_error()
        );
        let access_name = CString::new("system.posix_acl_access").unwrap();
        let acl_of = |path: &Path| {
            let file = std::fs::File::open(path).unwrap();
            source_replacement::xattrs::snapshot(&file)
                .unwrap()
                .get(access_name.as_c_str())
                .cloned()
        };
        let probe = folder.join("probe.txt");
        std::fs::write(&probe, "").unwrap();
        assert!(
            acl_of(&probe).is_some(),
            "a new file in the folder must inherit an access ACL for this test to mean anything"
        );
        assert_eq!(acl_of(&path), None);

        write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "new\n",
            &plain_config(),
            &serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        assert_eq!(acl_of(&path), None);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let mode = atomic_write_source(&path, b"third\n").unwrap().mode;
        eprintln!("inherited default-ACL write took {mode:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"third\n");
        assert_eq!(acl_of(&path), None);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn edit_keeps_hard_links_joined() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let other_name = dir.path().join("b.txt");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::hard_link(&path, &other_name).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "new\n",
            &plain_config(),
            &serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        assert_eq!(std::fs::read(&other_name).unwrap(), b"new\n");
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(std::fs::metadata(&other_name).unwrap().nlink(), 2);
    }

    /// A group other than the one new files get: any group as root, otherwise
    /// a supplementary group of the current user.
    fn foreign_group() -> Option<u32> {
        // SAFETY: these calls have no preconditions; the buffer is sized by
        // the first getgroups call.
        let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
        if euid == 0 {
            return Some(egid + 4242);
        }
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        let mut groups = vec![0; count.max(0) as usize];
        let count = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
        groups.truncate(count.max(0) as usize);
        groups.into_iter().find(|group| *group != egid)
    }

    #[test]
    fn edit_keeps_a_foreign_group_and_owner() {
        let Some(group) = foreign_group() else {
            // Without root or a supplementary group no file can be given a
            // foreign group, so there is nothing to observe on this host.
            eprintln!("skipped: the test user has no root access or supplementary group");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.txt");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::chown(&path, None, Some(group)).unwrap();
        write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "new\n",
            &plain_config(),
            &serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(metadata.gid(), group);
        assert_eq!(metadata.permissions().mode() & 0o777, 0o640);

        // As root, a file owned by another user must keep that owner too.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            std::os::unix::fs::chown(&path, Some(4242), None).unwrap();
            assert_eq!(
                atomic_write_source(&path, b"third\n").unwrap().mode,
                SourceWriteMode::InPlace
            );
            let metadata = std::fs::metadata(&path).unwrap();
            assert_eq!((metadata.uid(), metadata.gid()), (4242, group));
            assert_eq!(std::fs::read(&path).unwrap(), b"third\n");
        }
    }
}

/// In-place writes must never leave a file partly written, and must keep
/// set-id bits; Windows replacements must keep the file's own ACL.

#[cfg(test)]
mod in_place_write_tests {
    use super::*;

    fn plain_config() -> Config {
        Config {
            format_on_edit: false,
            ..Default::default()
        }
    }

    fn recovery_entries(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".aft-source-"))
            .collect()
    }

    #[test]
    fn failed_in_place_write_restores_every_link_and_removes_the_recovery_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("linked.txt");
        let other_name = dir.path().join("other.txt");
        let original = b"\xef\xbb\xbforiginal\r\n\xfflast";
        std::fs::write(&path, original).unwrap();
        std::fs::hard_link(&path, &other_name).unwrap();
        let result = atomic_write_source_with(&path, b"replacement\n", None, |file, _| {
            use std::io::Write;
            file.write_all(b"partial")?;
            Err(std::io::Error::other("injected write failure"))
        });
        let error = result.expect_err("the injected failure must be reported");
        assert!(
            error.to_string().contains("injected write failure"),
            "{error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read(&other_name).unwrap(), original);
        assert_eq!(recovery_entries(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn hard_linked_file_is_rewritten_in_place_on_every_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("linked.txt");
        let other_name = dir.path().join("other.txt");
        std::fs::write(&path, "old\r\n").unwrap();
        std::fs::hard_link(&path, &other_name).unwrap();
        let outcome = atomic_write_source(&path, b"new\r\n").unwrap();
        assert_eq!(outcome.mode, SourceWriteMode::InPlace);
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        assert_eq!(std::fs::read(&path).unwrap(), b"new\r\n");
        assert_eq!(std::fs::read(&other_name).unwrap(), b"new\r\n");
        assert_eq!(recovery_entries(dir.path()), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn hard_linked_restore_applies_saved_mode_without_replacing_either_name() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("linked.txt");
        let other_name = dir.path().join("other.txt");
        fs::write(&path, b"changed\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(&path, &other_name).unwrap();

        let outcome = atomic_write_source_with_mode(&path, b"original\n", Some(0o400)).unwrap();
        assert_eq!(outcome.mode, SourceWriteMode::InPlace);
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        for name in [path, other_name] {
            assert_eq!(fs::read(&name).unwrap(), b"original\n");
            assert_eq!(
                fs::metadata(&name).unwrap().permissions().mode() & 0o777,
                0o400
            );
        }
    }

    #[test]
    fn single_link_file_is_replaced_with_its_new_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single.txt");
        std::fs::write(&path, "\u{feff}old\r\n").unwrap();
        let outcome = atomic_write_source(&path, "\u{feff}new\r\n\u{e9}".as_bytes()).unwrap();
        assert_eq!(outcome.mode, SourceWriteMode::Replaced);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            "\u{feff}new\r\n\u{e9}".as_bytes()
        );
        assert_eq!(recovery_entries(dir.path()), Vec::<String>::new());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replacement_keeps_creation_date() {
        use std::os::darwin::fs::FileTimesExt;
        use std::time::{Duration, UNIX_EPOCH};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("created.txt");
        let file = std::fs::File::create(&path).unwrap();
        let date = UNIX_EPOCH + Duration::from_secs(1_234_567_890);
        file.set_times(std::fs::FileTimes::new().set_created(date))
            .unwrap();
        drop(file);

        let written = atomic_write_source(&path, b"new\n").unwrap();
        assert_eq!(written.mode, SourceWriteMode::Replaced);
        assert_eq!(std::fs::metadata(&path).unwrap().created().unwrap(), date);
    }

    /// Leave a recovery copy behind exactly as an interrupted in-place write
    /// would, then check the next write of the same file reports it.
    #[cfg(unix)]
    fn assert_leftover_copy_is_reported(path: &Path) {
        std::fs::write(path, "old\n").unwrap();
        let copy = source_recovery::save(&HeldEntry::of(path).unwrap(), b"old\n").unwrap();
        let copy = copy.shown();
        let outcome = atomic_write_source(path, b"new\n").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"new\n");
        assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
        assert!(outcome.warnings[0].starts_with("recovery_copy_found: "));
        assert!(
            outcome.warnings[0].contains(&copy.display().to_string()),
            "{:?}",
            outcome.warnings
        );
        assert_eq!(std::fs::read(copy).unwrap(), b"old\n");
    }

    #[cfg(unix)]
    #[test]
    fn leftover_copy_of_a_long_name_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        assert_leftover_copy_is_reported(&dir.path().join(format!("{}.txt", "n".repeat(230))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn leftover_copy_of_a_non_utf8_name_is_reported() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let name = std::ffi::OsStr::from_bytes(b"bad\xffname.txt");
        assert_leftover_copy_is_reported(&dir.path().join(name));
    }

    #[test]
    fn next_write_reports_a_leftover_recovery_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "old\n").unwrap();
        let leftover = dir
            .path()
            .join(format!(".aft-source-{}-notes.txt.orig", "0".repeat(32)));
        std::fs::write(&leftover, "saved\n").unwrap();
        let result = write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "new\n",
            &plain_config(),
            &serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        assert_eq!(
            result.write_warnings.len(),
            1,
            "{:?}",
            result.write_warnings
        );
        assert!(result.write_warnings[0].starts_with("recovery_copy_found: "));
        assert!(result.write_warnings[0].contains(&leftover.display().to_string()));
        assert_eq!(std::fs::read(&leftover).unwrap(), b"saved\n");
        let mut reply = serde_json::json!({});
        result.append_lsp_diagnostics_to(&mut reply);
        assert_eq!(reply["warnings"][0], result.write_warnings[0].as_str());
    }

    #[cfg(unix)]
    #[test]
    fn in_place_write_keeps_set_user_id_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool.sh");
        let other_name = dir.path().join("tool-link.sh");
        std::fs::write(&path, "echo old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o4755)).unwrap();
        if std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777 != 0o4755 {
            // Some sandboxes and nosuid mounts silently drop set-id bits, so
            // there is nothing to preserve on this host.
            eprintln!("skipped: this file system does not keep set-user-ID bits");
            return;
        }
        std::fs::hard_link(&path, &other_name).unwrap();
        let result = write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "echo new\n",
            &plain_config(),
            &serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(std::fs::read(&other_name).unwrap(), b"echo new\n");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o4755
        );
        assert!(
            result.write_warnings.is_empty(),
            "{:?}",
            result.write_warnings
        );
        assert_eq!(recovery_entries(dir.path()), Vec::<String>::new());
    }

    /// `icacls` output for one file, which lists explicit and inherited ACEs.
    #[cfg(windows)]
    fn icacls(path: &Path) -> String {
        let output = std::process::Command::new("icacls")
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// The access entries of `icacls` output for `path`, without the path
    /// itself or the summary line, so two files' DACLs can be compared.
    #[cfg(windows)]
    fn acl_entries(output: &str, path: &Path) -> Vec<String> {
        let shown = path.display().to_string();
        output
            .replace(&shown, "")
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("Successfully processed"))
            .map(str::to_owned)
            .collect()
    }

    #[cfg(windows)]
    #[test]
    fn replace_keeps_an_explicit_windows_acl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");
        std::fs::write(&path, "old\n").unwrap();
        // Backup Operators (S-1-5-32-551) never appear in a temp folder's
        // inherited ACL, so this entry exists only on the file itself.
        let granted = std::process::Command::new("icacls")
            .arg(&path)
            .args(["/grant", "*S-1-5-32-551:(R)"])
            .output()
            .unwrap();
        assert!(granted.status.success(), "{granted:?}");
        let before = icacls(&path);
        assert!(
            before.contains("Backup Operators") || before.contains("S-1-5-32-551"),
            "{before}"
        );
        write_format_validate(
            &crate::edit::test_launcher::Unconfined,
            &path,
            "new\n",
            &plain_config(),
            &serde_json::json!({}),
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        assert_eq!(icacls(&path), before);
        let outcome = atomic_write_source(&path, b"third\n").unwrap();
        assert_eq!(outcome.mode, SourceWriteMode::Replaced);
        assert_eq!(std::fs::read(&path).unwrap(), b"third\n");
        assert_eq!(icacls(&path), before);
        assert_eq!(recovery_entries(dir.path()), Vec::<String>::new());
    }

    /// The current user's SID, from `whoami /user`.
    #[cfg(windows)]
    fn current_user_sid() -> String {
        let output = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        text.trim()
            .rsplit(',')
            .next()
            .unwrap()
            .trim_matches('"')
            .to_owned()
    }

    /// A file readable only by its owner sits in a folder that admits more
    /// users. The replacement temporary must carry the file's DACL before
    /// any content reaches it; the writer callback observes the temporary
    /// after the DACL step and before `ReplaceFileW`.
    #[cfg(windows)]
    #[test]
    fn replacement_temporary_never_has_a_wider_dacl_than_the_file() {
        let dir = tempfile::tempdir().unwrap();
        // Make the folder admit more users than the file will: Everyone may
        // read anything created here. Runner temp folders differ in what new
        // files get, so the test sets the wider entry itself.
        let widened = std::process::Command::new("icacls")
            .arg(dir.path())
            .args(["/grant", "*S-1-1-0:(OI)(CI)(R)"])
            .output()
            .unwrap();
        assert!(widened.status.success(), "{widened:?}");
        let path = dir.path().join("strict.txt");
        std::fs::write(&path, "old\n").unwrap();
        let restricted = std::process::Command::new("icacls")
            .arg(&path)
            .args([
                "/inheritance:r",
                "/grant:r",
                &format!("*{}:(F)", current_user_sid()),
            ])
            .output()
            .unwrap();
        assert!(restricted.status.success(), "{restricted:?}");
        let before = icacls(&path);
        // The strict file must differ from what a new file in this folder gets
        // (the folder's inheritable Everyone entry), or a temporary that
        // inherited the folder's entries would pass too.
        let sibling = dir.path().join("fresh.txt");
        std::fs::write(&sibling, "fresh\n").unwrap();
        let inherited = icacls(&sibling);
        assert_ne!(
            acl_entries(&inherited, &sibling),
            acl_entries(&before, &path),
            "the restricted file must have a narrower DACL than the folder gives: {before}"
        );
        std::fs::remove_file(&sibling).unwrap();
        let mut seen = None;
        let outcome = atomic_write_source_with(&path, b"new\n", None, |file, bytes| {
            use std::io::Write;
            let temporaries: Vec<String> = recovery_entries(dir.path())
                .into_iter()
                .filter(|name| name.ends_with(".tmp"))
                .collect();
            assert_eq!(temporaries.len(), 1, "{temporaries:?}");
            let temporary = dir.path().join(&temporaries[0]);
            seen = Some((icacls(&temporary), temporary));
            file.write_all(bytes)
        })
        .unwrap();
        assert_eq!(outcome.mode, SourceWriteMode::Replaced);
        let (temporary_acl, temporary) = seen.expect("the writer saw the temporary");
        assert_eq!(
            acl_entries(&temporary_acl, &temporary),
            acl_entries(&before, &path),
            "the temporary must carry exactly the file's own DACL"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        assert_eq!(
            acl_entries(&icacls(&path), &path),
            acl_entries(&before, &path)
        );
    }

    /// An in-place write's recovery copy must carry exactly the file's own
    /// DACL, not the folder's inheritable entries.
    #[cfg(windows)]
    #[test]
    fn in_place_recovery_copy_carries_the_files_own_dacl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("linked.txt");
        let other_name = dir.path().join("other.txt");
        std::fs::write(&path, "old\n").unwrap();
        let granted = std::process::Command::new("icacls")
            .arg(&path)
            .args(["/grant", "*S-1-5-32-551:(R)"])
            .output()
            .unwrap();
        assert!(granted.status.success(), "{granted:?}");
        std::fs::hard_link(&path, &other_name).unwrap();
        let before = icacls(&path);
        let mut copy_acl = None;
        let mut copy_path = None;
        let outcome = atomic_write_source_with(&path, b"new\n", None, |file, bytes| {
            use std::io::Write;
            let copies = recovery_entries(dir.path());
            assert_eq!(copies.len(), 1, "{copies:?}");
            assert!(copies[0].ends_with("-linked.txt.orig"), "{copies:?}");
            let copy = dir.path().join(&copies[0]);
            assert_eq!(std::fs::read(&copy).unwrap(), b"old\n");
            copy_acl = Some(icacls(&copy));
            copy_path = Some(copy);
            file.write_all(bytes)
        })
        .unwrap();
        assert_eq!(outcome.mode, SourceWriteMode::InPlace);
        let copy_acl = copy_acl.expect("the writer saw the recovery copy");
        assert!(
            copy_acl.contains("Backup Operators") || copy_acl.contains("S-1-5-32-551"),
            "{copy_acl}"
        );
        assert_eq!(
            acl_entries(&copy_acl, &copy_path.expect("copy path")),
            acl_entries(&before, &path),
            "the copy must carry exactly the file's own DACL"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        assert_eq!(std::fs::read(&other_name).unwrap(), b"new\n");
        assert_eq!(icacls(&path), before);
        assert_eq!(recovery_entries(dir.path()), Vec::<String>::new());
    }
}

/// Capture the mutation baseline together with the text used to parse imports.

#[doc(hidden)]
pub fn parse_file_imports_observed(
    path: &std::path::Path,
    lang: crate::parser::LangId,
) -> Result<
    (
        String,
        tree_sitter::Tree,
        crate::imports::ImportBlock,
        EditObservation,
    ),
    crate::error::AftError,
> {
    let (bytes, observation) =
        read_edit_bytes(path).map_err(|error| crate::error::AftError::FileNotFound {
            path: format!("{}: {error}", path.display()),
        })?;
    text_target::require_text(path, &bytes)?;
    let source = std::str::from_utf8(&bytes)
        .expect("text target was checked")
        .to_owned();
    let tree = crate::parser::parse_source_with_cached_parser(path, &source, lang)?;
    let block = crate::imports::parse_imports(&source, &tree, lang);
    Ok((source, tree, block, observation))
}

#[doc(hidden)]
pub fn report_file_with_input_paths(
    file: &str,
    old_path: Option<&str>,
    before: Option<&str>,
    after: Option<&str>,
    change: &'static str,
    input_paths: Option<(&str, Option<&str>)>,
) {
    #[cfg(any(test, feature = "test-support"))]
    REPORTED_FILES.with(|capture| {
        if let Some(files) = capture.borrow_mut().as_mut() {
            files.push((file.to_string(), change));
        }
    });
    if let Some(reporter) = FILE_REPORTER.get() {
        reporter(file, old_path, before, after, change, input_paths);
    }
}

/// Like [`atomic_write_source`], but publish the supplied Unix mode with the
/// restored bytes. With no mode, keep the ordinary source-write permissions.

pub(crate) fn atomic_write_source_with_mode(
    path: &Path,
    bytes: &[u8],
    restore_mode: Option<u32>,
) -> std::io::Result<SourceWriteOutcome> {
    write_source_and_log(
        path,
        bytes,
        restore_mode,
        SourceWriteTarget::ReplaceOrCreate,
    )
}

/// Write a source file, and log where the time went if it was slow.
fn write_source_and_log(
    path: &Path,
    bytes: &[u8],
    restore_mode: Option<u32>,
    target: SourceWriteTarget<'_>,
) -> std::io::Result<SourceWriteOutcome> {
    let started = std::time::Instant::now();
    let result = atomic_write_source_to(path, bytes, restore_mode, target, |file, bytes| {
        use std::io::Write;
        file.write_all(bytes)
    });
    crate::backup::latency::log_if_slow(
        "write",
        &crate::backup::latency::Part::WRITE,
        started.elapsed(),
        path,
    );
    result
}

#[cfg(unix)]
fn set_source_mode(file: &std::fs::File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let wanted = mode & 0o7777;
    if file.metadata()?.permissions().mode() & 0o7777 != wanted {
        file.set_permissions(std::fs::Permissions::from_mode(wanted))?;
        if file.metadata()?.permissions().mode() & 0o7777 != wanted {
            return Err(std::io::Error::other(format!(
                "restored mode {wanted:o} did not read back"
            )));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub enum LineEnding {
    Lf,
    Crlf,
}

impl LineEnding {
    /// Mixed files use their majority ending; ties and files without newlines use LF.
    pub fn dominant(source: &str) -> Self {
        let (mut lf, mut crlf) = (0, 0);
        for (index, _) in source.match_indices('\n') {
            if index > 0 && source.as_bytes()[index - 1] == b'\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
        if crlf > lf {
            Self::Crlf
        } else {
            Self::Lf
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
        }
    }

    pub fn normalize(self, text: &str) -> Cow<'_, str> {
        let wants_crlf = matches!(self, Self::Crlf);
        if !text.match_indices('\n').any(|(index, _)| {
            let has_crlf = index > 0 && text.as_bytes()[index - 1] == b'\r';
            has_crlf != wants_crlf
        }) {
            return Cow::Borrowed(text);
        }
        let mut normalized = String::with_capacity(text.len());
        self.push_normalized(&mut normalized, text);
        Cow::Owned(normalized)
    }

    /// Normalize only the inserted text. A carriage return not followed by LF is content.
    pub fn push_normalized(self, output: &mut String, text: &str) {
        for segment in text.split_inclusive('\n') {
            if let Some(line) = segment.strip_suffix('\n') {
                output.push_str(line.strip_suffix('\r').unwrap_or(line));
                output.push_str(self.as_str());
            } else {
                output.push_str(segment);
            }
        }
    }
}

#[doc(hidden)]
pub fn render_edit_diff(
    result: &mut serde_json::Value,
    params: &serde_json::Value,
    file: &str,
    before: &str,
    after: &str,
) {
    let wants_counts = wants_diff(params);
    let capture = display_diff::active();
    if wants_counts || capture {
        let mut budget = DiffBudget::new(1);
        let (patch, info) = response_diff(params, file, before, after, &mut budget);
        if capture {
            display_diff::record(&info, before, after, patch.as_deref());
        }
        result["metadata"] = serde_json::json!({ "diff": patch });
        if wants_counts {
            result["diff"] = info;
        }
        budget.finish(result);
    } else {
        attach_mutation_diff(result, file, before, after);
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub static LINE_OFFSET_BYTES_SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static EXCERPT_COPIED_LINES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static WRITE_PIPELINE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Makes the next in-place writes behave as if the system dropped the
    /// file's mode and refused to restore it, so callers' warning plumbing
    /// can be tested without a file owned by another user.
    pub static FORCE_MODE_RESTORE_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub static A03_DIFF_CONSTRUCTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub static A03_LINE_INDEX_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub static A03_HANDLER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub static A03_SYNTAX_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
