use super::Starter;
use serde_json::json;
use std::io;
use std::path::{Path, PathBuf};

pub(super) fn executable(folder: &Path, name: &str) -> PathBuf {
    folder.join(format!("{name}.exe"))
}

pub(super) fn program_text(path: &Path) -> Option<String> {
    path.to_str()?;
    Some(
        crate::windows_path::normalize_windows_path(path)
            .into_os_string()
            .into_string()
            .ok()?,
    )
}

pub(super) fn program_files(path: &Path) -> [PathBuf; 2] {
    [path.to_path_buf(), path.with_extension("json")]
}

pub(super) fn write_data(path: &Path, data: &str) -> io::Result<()> {
    crate::private_storage::write(path, data)
}

pub(super) fn install(
    path: &Path,
    program: &str,
    starter: &Starter,
    starts: &str,
    launcher: &Path,
) -> io::Result<()> {
    // The MXC launcher reads this sibling file in its SSH starter mode. Only
    // this call's read-only profile makes the executable and file visible.
    let keys = starter
        .keys
        .iter()
        .map(|key| {
            json!({
                "name": key.name, "original": key.original,
                "copy": key.argument, "prepended": key.prepended,
            })
        })
        .collect::<Vec<_>>();
    let config = json!({
        "program": program, "ssh": starter.ssh, "known_hosts": starter.option,
        "starts": starts, "keys": keys,
    });
    crate::private_storage::write(&path.with_extension("json"), serde_json::to_vec(&config)?)?;
    crate::private_storage::write_executable(path, &std::fs::read(launcher)?)
}
