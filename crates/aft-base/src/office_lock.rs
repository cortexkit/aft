//! Owner files that warn against replacing an open Office document.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;

use crate::error::AftError;

#[derive(Clone, Copy)]
pub enum OfficeWrite {
    Edit,
    Restore,
}

/// Refuse to replace an Office document while its app has an owner file beside it.
/// Use the extension even if the document is missing: a restore can recreate it.
pub fn check_office_lock(path: &Path, write: OfficeWrite) -> Result<(), AftError> {
    let app = match path.extension().and_then(OsStr::to_str) {
        Some(ext) => match ext.to_ascii_lowercase().as_str() {
            "doc" | "docx" | "docm" | "dotx" | "dotm" => "Word",
            "xls" | "xlsx" | "xlsm" | "xltx" | "xltm" | "xlsb" => "Excel",
            "ppt" | "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm" => "PowerPoint",
            "odt" | "ods" | "odp" => "LibreOffice",
            _ => return Ok(()),
        },
        None => return Ok(()),
    };
    let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else {
        return Ok(());
    };
    for (lock, program) in lock_file_beside(leaf)
        .into_iter()
        .zip([app, app, "LibreOffice"])
    {
        let message = match std::fs::symlink_metadata(parent.join(&lock)) {
            Ok(_) => {
                let result = match write {
                    OfficeWrite::Edit => "the change",
                    OfficeWrite::Restore => "the restored version",
                };
                // A program that crashed leaves its owner file behind.
                format!(
                    "{} is open in {program}. Close it there first; otherwise {program} would overwrite {result}. If it isn't open there any more, delete the leftover `{}` beside it.",
                    leaf.to_string_lossy(),
                    lock.to_string_lossy(),
                )
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => format!(
                "Couldn't check whether {} is open: {error}",
                leaf.to_string_lossy()
            ),
        };
        return Err(AftError::InvalidRequest { message });
    }
    Ok(())
}

/// Given a file's basename, return the names of its possible Office and LibreOffice locks.
pub fn lock_file_beside(name: impl AsRef<OsStr>) -> [OsString; 3] {
    fn affix(prefix: &str, name: &OsStr, suffix: &str) -> OsString {
        let mut result = OsString::from(prefix);
        result.push(name);
        result.push(suffix);
        result
    }
    let name = name.as_ref();
    // Word also replaces the first two characters of longer basenames with ~$.
    let shortened = name
        .to_str()
        .and_then(|name| {
            name.char_indices()
                .nth(2)
                .map(|(offset, _)| &name[offset..])
        })
        .map_or(name, OsStr::new);
    [
        affix("~$", name, ""),
        affix("~$", shortened, ""),
        affix(".~lock.", name, "#"),
    ]
}
