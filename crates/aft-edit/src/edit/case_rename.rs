use std::fs;
use std::io;
use std::path::Path;

use aft_base::held_entry::HeldEntry;

/// Distinguish a case alias from a separate file, including hard links and symlinks.
pub fn is_case_only_alias(source: &Path, destination: &Path) -> bool {
    source.file_name() != destination.file_name()
        && source
            .to_string_lossy()
            .eq_ignore_ascii_case(&destination.to_string_lossy())
        && fs::symlink_metadata(source).is_ok_and(|metadata| !metadata.file_type().is_symlink())
        && fs::symlink_metadata(destination)
            .is_ok_and(|metadata| !metadata.file_type().is_symlink())
        && fs::canonicalize(source)
            .ok()
            .zip(fs::canonicalize(destination).ok())
            .is_some_and(|(source, destination)| source == destination)
}

/// Force the directory to record the requested spelling, even if a direct
/// case-only rename would be a no-op on this filesystem.
pub fn rename(source: &Path, destination: &Path) -> io::Result<()> {
    aft_base::settings_approval::before_write(destination)?;
    let (source, destination) = (HeldEntry::of(source)?, HeldEntry::of(destination)?);
    super::remote_links::check_entry(&source)?;
    let temporary = source.sibling(format!(".aft-case-rename-{}", crate::backup::new_op_id()));
    temporary.create_folder(None)?;
    // The folder is open only inside this step: Windows does not remove an
    // open folder.
    let renamed = temporary.child("file").and_then(|intermediate| {
        source.rename_new(&intermediate)?;
        let Err(error) = intermediate.rename_new(&destination) else {
            return Ok(());
        };
        Err(match intermediate.rename_new(&source) {
            Ok(()) => error,
            Err(restore_error) => io::Error::other(format!(
                "{error}; restore failed: {restore_error}; source retained at {}",
                intermediate.shown().display()
            )),
        })
    });
    // This leaves a folder that still holds the source.
    let _ = temporary.remove_folder();
    renamed
}

pub(crate) fn restore_source(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
) -> io::Result<super::SourceWriteOutcome> {
    // A case-only move records one backup under the original spelling. Undo
    // must restore that spelling too, including on an in-place content write.
    let renamed_from = fs::canonicalize(path)
        .ok()
        .and_then(|actual| Some(path.with_file_name(actual.file_name()?)))
        .filter(|actual| is_case_only_alias(actual, path));
    if let Some(actual) = &renamed_from {
        rename(actual, path)?;
    }
    let result = super::atomic_write_source_with_mode(path, bytes, mode);
    if let (Err(error), Some(actual)) = (&result, &renamed_from) {
        rename(path, actual).map_err(|rename| {
            io::Error::other(format!("{error}; could not restore filename: {rename}"))
        })?;
    }
    result
}

/// Rename `source` to `destination`, in the folders that were checked for
/// them. Fails if something stands at the destination.
pub fn rename_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    let (source, destination) = (HeldEntry::of(source)?, HeldEntry::of(destination)?);
    super::remote_links::check_entry(&source)?;
    source.rename_new(&destination)
}
