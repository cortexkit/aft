use crate::exec_remote::types::{IGNORED_FILES_MAX_BYTES, IGNORED_FILES_MAX_COUNT};
use cortexkit_worktree_include::{ListError, Options, SkipReason};
use std::fmt::Write as _;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path};

const LIST: &str = ".worktreeinclude";
const OVER_CAP: &str = "over the cap (64 files or 16 MiB)";

#[derive(Default)]
pub(super) struct Inputs {
    pub(super) paths: Vec<String>,
    pub(super) report: Option<String>,
}

fn skip(report: &mut String, path: &str, reason: &str) {
    // Quote names so control characters cannot add lines to the report.
    let _ = write!(report, "\n  skipped {path:?}: {reason}");
}

pub(super) fn select(root: &Path) -> Inputs {
    // Resolve checkout aliases before inspecting paths inside the checkout.
    let root = match root.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Inputs::default(),
        Err(_) => return unavailable(),
    };
    let mut report = match fs::symlink_metadata(root.join(LIST)) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return report_only(format!("Skipped {LIST}: symlink."));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Inputs::default(),
        Err(_) => return report_only(format!("Could not read {LIST}.")),
        Ok(_) => format!("Read {LIST}."),
    };
    // Patterns matching nothing are not reported. Recheck only selected paths
    // so a file that disappears after selection can be reported as missing.
    let selection = match cortexkit_worktree_include::select(&root, &Options::default()) {
        Ok(selection) => selection,
        Err(ListError::InvalidLine {
            line_number, line, ..
        }) => {
            let line = crate::log_redact::aft_redactor(&line);
            return report_only(format!("Rejected {LIST} line {line_number}: {line:?}"));
        }
        Err(ListError::Read { .. }) => return report_only(format!("Could not read {LIST}.")),
        Err(ListError::EntryLimit { .. }) => {
            return report_only(format!("Skipped {LIST}: too many entries to scan."));
        }
        Err(_) => return unavailable(),
    };

    for entry in selection.skipped {
        let reason = match entry.reason {
            SkipReason::Symlink => "symlink",
            SkipReason::OutsideRoot => "outside the checkout",
            SkipReason::NotRegularFile => "not a regular file",
            SkipReason::NonUtf8Path => "path is not UTF-8",
            SkipReason::CredentialName => "secret-looking name",
            SkipReason::OverCap => OVER_CAP,
            _ => "not eligible",
        };
        skip(&mut report, &entry.path, reason);
    }
    let mut paths = Vec::new();
    let mut remaining = IGNORED_FILES_MAX_BYTES;
    for entry in selection.selected {
        // Older ck-motor build runners interpret a leading colon as Git pathspec syntax.
        if entry.path.starts_with(':') {
            skip(&mut report, &entry.path, r#"name starts with ":""#);
            continue;
        }
        let name = entry.path.rsplit('/').next().unwrap_or_default();
        if cortexkit_worktree_include::is_credential_name(name)
            || aft_base::cortexkit_data::is_credential_name(name)
        {
            skip(&mut report, &entry.path, "secret-looking name");
            continue;
        }
        let bytes = match current_size(&root, Path::new(&entry.path)) {
            Ok(bytes) => bytes,
            Err(reason) => {
                skip(&mut report, &entry.path, reason);
                continue;
            }
        };
        if paths.len() >= IGNORED_FILES_MAX_COUNT || bytes > remaining {
            skip(&mut report, &entry.path, OVER_CAP);
            continue;
        }
        remaining -= bytes;
        let _ = write!(report, "\n  requested for upload: {:?}", entry.path);
        paths.push(entry.path);
    }
    Inputs {
        paths,
        report: Some(report),
    }
}

pub(super) fn unavailable() -> Inputs {
    report_only(format!("Could not select files from {LIST}."))
}

fn report_only(report: String) -> Inputs {
    Inputs {
        paths: Vec::new(),
        report: Some(report),
    }
}

// The request only names files. The runner must check them again when it opens
// them because the checkout can change between selection and snapshot.
fn current_size(root: &Path, relative: &Path) -> Result<u64, &'static str> {
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err("outside the checkout");
    }
    let mut path = root.to_path_buf();
    let mut metadata = path_metadata(&path)?;
    for part in relative.components() {
        path.push(part);
        metadata = path_metadata(&path)?;
    }
    if !metadata.is_file() {
        return Err("not a regular file");
    }
    let resolved = path.canonicalize().map_err(path_error)?;
    if !resolved.starts_with(root) {
        return Err("outside the checkout");
    }
    if resolved != path {
        return Err("symlink");
    }
    Ok(metadata.len())
}

fn path_metadata(path: &Path) -> Result<Metadata, &'static str> {
    let metadata = path.symlink_metadata().map_err(path_error)?;
    if metadata.file_type().is_symlink() {
        return Err("symlink");
    }
    Ok(metadata)
}

fn path_error(error: io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => "missing",
        _ => "could not check the path",
    }
}

#[cfg(test)]
#[path = "worktree_inputs_tests.rs"]
mod tests;
