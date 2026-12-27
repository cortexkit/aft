use super::task_child;
use crate::ssh_arguments::{self, Kind};
use serde::Deserialize;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    program: PathBuf,
    ssh: PathBuf,
    known_hosts: String,
    starts: PathBuf,
    keys: Vec<(String, String)>,
}

pub(super) fn run_if_starter() -> Option<i32> {
    let executable = std::env::current_exe().ok()?;
    let kind = match executable
        .file_stem()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "ssh" => Kind::Ssh,
        "scp" => Kind::Scp,
        "sftp" => Kind::Sftp,
        _ => return None,
    };
    Some(match run(kind, &executable.with_extension("json")) {
        Ok(code) => code,
        Err(error) => {
            task_child::debug(&format!("MXC SSH starter failed: {error}"));
            78
        }
    })
}

fn run(kind: Kind, config: &Path) -> io::Result<i32> {
    let Config {
        program,
        ssh,
        known_hosts,
        starts,
        keys,
    } = serde_json::from_reader(File::open(config)?)?;
    if !program.is_absolute() || !ssh.is_absolute() {
        return Err(io::Error::other(
            "the SSH starter needs absolute program paths",
        ));
    }
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let options = ssh_arguments::options(kind, args.iter().map(|arg| arg.to_str()));
    let mut added = Vec::<OsString>::new();
    if options.use_known_hosts {
        added.extend(["-o".into(), known_hosts.into()]);
        if !options.jump {
            // This marker is only a hint for AFT's diagnostic; it grants no access.
            let _ = OpenOptions::new()
                .append(true)
                .create(true)
                .open(starts)
                .and_then(|mut file| file.write_all(b"."));
        }
    }
    for (name, copy) in keys {
        if options
            .identities
            .iter()
            .any(|arg| ssh_arguments::names_key(arg, &name))
        {
            added.extend(["-i".into(), copy.into()]);
        }
    }
    if kind != Kind::Ssh && !options.own_ssh {
        // scp/sftp pass -i/-o to their ssh. Use the already verified sibling
        // rather than a second starter or an installation found on a changed PATH.
        added.extend(["-S".into(), ssh.into_os_string()]);
    }
    let args = std::iter::once(program.as_os_str())
        .chain(added.iter().map(OsString::as_os_str))
        .chain(args.iter().map(OsString::as_os_str));
    let mut command_line = ssh_arguments::command_line(args.map(OsStr::encode_wide));
    task_child::launch_line(Some(program.as_os_str()), &mut command_line)
}
