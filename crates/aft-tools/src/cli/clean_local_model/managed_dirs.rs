use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::path::Path;

use aft_index::{with_install_lock, MANAGED_RUNTIME_MARKER};

use super::Report;

pub(super) fn directory(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !is_reparse_point(&metadata) => Ok(Some(metadata)),
        Ok(_) => Err(io::Error::other(format!(
            "{} is not a real directory",
            path.display()
        ))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("{}: {error}", path.display()),
        )),
    }
}

fn is_reparse_point(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    return std::os::windows::fs::MetadataExt::file_attributes(metadata) & 0x400 != 0;
    #[cfg(not(windows))]
    return metadata.is_symlink();
}

fn same_device(root: &Metadata, entry: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        root.dev() == entry.dev()
    }
    #[cfg(not(unix))]
    {
        let _ = (root, entry);
        true
    }
}

fn managed_directory(path: &Path, root: &Metadata) -> io::Result<Option<Metadata>> {
    let metadata = directory(path)?;
    if metadata
        .as_ref()
        .is_some_and(|metadata| !same_device(root, metadata))
    {
        return Err(io::Error::other(format!(
            "refusing to cross a filesystem boundary at {}",
            path.display()
        )));
    }
    Ok(metadata)
}

fn contains_override(path: &Path, ort_override: Option<&Path>) -> bool {
    let Some(override_path) = ort_override else {
        return false;
    };
    override_path.starts_with(path)
        || fs::canonicalize(path).ok().is_some_and(|root| {
            // A library may itself be a link. Guard both its name and its target.
            fs::canonicalize(override_path).is_ok_and(|library| library.starts_with(&root))
                || override_path.parent().is_some_and(|parent| {
                    fs::canonicalize(parent).is_ok_and(|parent| parent.starts_with(&root))
                })
        })
}

pub(super) fn clean_model(
    storage: &Path,
    storage_meta: &Metadata,
    ort_override: Option<&Path>,
    yes: bool,
    report: &mut Report,
) {
    let parent = storage.join("semantic");
    match managed_directory(&parent, storage_meta) {
        Ok(Some(_)) => {}
        Ok(None) => return,
        Err(error) => return report.fail("model", error.to_string()),
    }
    let path = parent.join("models");
    match managed_directory(&path, storage_meta) {
        Ok(Some(_)) if contains_override(&path, ort_override) => {
            report.keep(
                "model",
                format!("{} contains ORT_DYLIB_PATH", path.display()),
            );
            return;
        }
        Ok(Some(_)) => {}
        Ok(None) => return,
        Err(error) => return report.fail("model", error.to_string()),
    }
    clean_directory("model", &path, yes, report);
}

pub(super) fn clean_runtime(
    storage: &Path,
    storage_meta: &Metadata,
    ort_override: Option<&Path>,
    yes: bool,
    report: &mut Report,
) {
    let base = storage.join("onnxruntime");
    let base_meta = match managed_directory(&base, storage_meta) {
        Ok(Some(meta)) => meta,
        Ok(None) => return,
        Err(error) => return report.fail("runtime", error.to_string()),
    };
    if yes {
        match with_install_lock(&base, || {
            clean_runtime_versions(&base, &base_meta, ort_override, true, report)
        }) {
            Ok(Some(())) => {
                // This is only an empty directory cleanup; foreign or newly
                // downloaded files always keep their parent directory.
                let _ = fs::remove_dir(&base);
            }
            Ok(None) => report.fail(
                "runtime",
                "ONNX Runtime is being installed; try again later",
            ),
            Err(error) => report.fail("runtime", format!("{}: {error}", base.display())),
        }
    } else {
        clean_runtime_versions(&base, &base_meta, ort_override, false, report);
    }
}

fn clean_runtime_versions(
    base: &Path,
    base_meta: &Metadata,
    ort_override: Option<&Path>,
    yes: bool,
    report: &mut Report,
) {
    let entries = match fs::read_dir(base) {
        Ok(entries) => entries,
        Err(error) => return report.fail("runtime", format!("{}: {error}", base.display())),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                report.fail("runtime", format!("{}: {error}", base.display()));
                continue;
            }
        };
        let path = entry.path();
        match entry.file_type() {
            // The lock and installer scratch files are not installed versions.
            Ok(kind) if !kind.is_dir() && !kind.is_symlink() => continue,
            Ok(_) => {}
            Err(error) => {
                report.fail("runtime", format!("{}: {error}", path.display()));
                continue;
            }
        }
        match managed_directory(&path, base_meta) {
            Ok(Some(_)) => {}
            Ok(None) => continue,
            Err(error) => {
                report.keep("runtime", error.to_string());
                continue;
            }
        }
        if contains_override(&path, ort_override) {
            report.keep(
                "runtime",
                format!("{} contains ORT_DYLIB_PATH", path.display()),
            );
            continue;
        }
        match fs::symlink_metadata(path.join(MANAGED_RUNTIME_MARKER)) {
            Ok(metadata) if metadata.is_file() && !is_reparse_point(&metadata) => {
                clean_directory("runtime", &path, yes, report);
            }
            Ok(_) => report.keep(
                "runtime",
                format!("{} has no regular AFT installer marker", path.display()),
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                report.keep(
                    "runtime",
                    format!("{} has no AFT installer marker", path.display()),
                );
            }
            Err(error) => report.fail("runtime", format!("{}: {error}", path.display())),
        }
    }
}

fn clean_directory(what: &'static str, path: &Path, yes: bool, report: &mut Report) {
    let bytes = match directory_bytes(path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return,
        Err(error) => return report.fail(what, error.to_string()),
    };
    match if yes {
        fs::remove_dir_all(path)
    } else {
        Ok(())
    } {
        Ok(()) => report.remove(what, bytes),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            if let Ok(Some(left)) = directory_bytes(path) {
                if left < bytes {
                    report.remove(what, bytes - left);
                }
            }
            report.fail(what, format!("{}: {error}", path.display()));
        }
    }
}

fn directory_bytes(path: &Path) -> io::Result<Option<u64>> {
    let Some(root) = directory(path)? else {
        return Ok(None);
    };
    let mut dirs = vec![path.to_owned()];
    let mut bytes = 0;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.is_symlink() {
                // Hugging Face snapshots and ONNX library aliases can link to
                // files. Directory removal unlinks those names without walking them.
                continue;
            }
            if is_reparse_point(&metadata) || !same_device(&root, &metadata) {
                return Err(io::Error::other(format!(
                    "refusing to cross a filesystem boundary at {}",
                    path.display()
                )));
            }
            if metadata.is_dir() {
                dirs.push(path);
            } else if metadata.is_file() {
                bytes += metadata.len();
            }
        }
    }
    Ok(Some(bytes))
}
