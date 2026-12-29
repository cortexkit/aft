use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::bash_permissions::scan::guarded_search::PROGRAMS;

pub(crate) fn prepend(
    storage: &Path,
    home: &Path,
    env: &mut HashMap<String, String>,
) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let dir = storage.join(super::SHIMS_DIR_NAME).join("search");
    for program in PROGRAMS {
        super::write_hook_if_changed(&dir.join(program), &script(&exe, &dir, home, program))?;
    }
    let old = env
        .get("PATH")
        .map(OsString::from)
        .unwrap_or_else(|| crate::effective_path::effective_path().to_os_string());
    let new = std::env::join_paths(
        std::iter::once(dir.clone())
            .chain(std::env::split_paths(&old).filter(|entry| entry != &dir)),
    )
    .map_err(|error| error.to_string())?;
    env.insert(
        "PATH".into(),
        new.into_string()
            .map_err(|_| "search shim PATH is not UTF-8")?,
    );
    Ok(())
}

fn script(exe: &Path, dir: &Path, home: &Path, program: &str) -> Vec<u8> {
    fn quote(out: &mut Vec<u8>, word: &OsStr) {
        out.push(b'\'');
        for &byte in word.as_bytes() {
            if byte == b'\'' {
                out.extend_from_slice(b"'\\''");
            } else {
                out.push(byte);
            }
        }
        out.push(b'\'');
    }
    let mut out = b"#!/bin/sh\nexec ".to_vec();
    quote(&mut out, exe.as_os_str());
    out.extend_from_slice(b" --guarded-search ");
    quote(&mut out, dir.as_os_str());
    out.push(b' ');
    quote(&mut out, home.as_os_str());
    out.push(b' ');
    out.extend_from_slice(program.as_bytes());
    out.extend_from_slice(b" \"$@\"\n");
    out
}
